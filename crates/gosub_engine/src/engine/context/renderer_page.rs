//! [`RendererPage`]: a page in a renderer process, which is a [`DocumentState`] as the
//! engine has for a document of its own, run by the broker's requests instead of by a tab.
//!
//! What a renderer adds is here: the parse through the broker's loader, each request turned
//! into [`PageCommand`]s, and the answer the broker needs (tiles by content hash, hit
//! regions, effects).

use super::document::{DocumentState, Hover, LaidOut, MediaPreferences, PageResources, PageSettings, PageSetup};
use super::page_command::{PageCommand, RenderKind};
use super::page_update::PageUpdate;
use super::{install_media_environment, media_environment, DamageLevel};
use crate::engine::events::CursorShape;
use crate::engine::input::{self, EventHost as _, PageInput};
use crate::engine::resource_pipeline::{html, webfonts};
use crate::engine::script::{unavailable, ErrorSink};
use crate::fork_server::protocol::{
    Effect, HitCursor, HitRegion, InputEvent, MediaPrefs, PageSummary, MAX_FRAGMENT_TARGETS,
};
use crate::fork_server::renderer::{
    collect_hit_regions, describe_hit, InputPass, PageRequest, RenderPass, TileShipper, EVICT_MARGIN_VIEWPORTS,
    TILE_SIZE,
};
use crate::html::RenderConfiguration;
use crate::net::resource_loader::ResourceLoader;
use crate::net::types::ResourceKind;
use crate::tab::MediaOverrides;
use gosub_css3::media_query::{ColorScheme, ReducedMotion};
use gosub_html5::document::builder::DocumentBuilderImpl;
use gosub_html5::parser::{Html5Parser, Html5ParserOptions, ScriptSource};
use gosub_interface::css3::CssSystem as _;
use gosub_interface::document::Document as _;
use gosub_interface::font_system::FontSystem;
use gosub_interface::node::QuirksMode;
use gosub_interface::script::ScriptError;
use gosub_render_pipeline::common::media::MediaStore;
use gosub_render_pipeline::layouter::LayoutElementId;
use gosub_render_pipeline::rasterizer::{BakedTile, RasterStrategy, Rasterable};
use gosub_render_pipeline::render::backend::TileAnchor;
use gosub_render_pipeline::render::Viewport;
use gosub_render_pipeline::tile_budget::{raster_columns, raster_window};
use gosub_script_thread::{HostFactory, InlinePage, ScriptAlarm};
use gosub_shared::byte_stream::{ByteStream, Encoding};
use gosub_shared::node::NodeId;
use gosub_shared::timing::Timing;
use parking_lot::Mutex;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use url::Url;

/// What a page's scripts run with in a renderer.
pub(crate) struct PageScripts {
    /// Makes the host for the first script.
    pub host: HostFactory,
    /// How long one script or listener may run.
    pub limit: Duration,
    /// The URL of the script that is running.
    pub origin: Arc<Mutex<String>>,
    pub alarm: Box<dyn ScriptAlarm>,
    /// Gets the scripts of the parse that fail.
    pub on_error: ErrorSink,
    /// Where the text of an external script comes from.
    pub sources: Arc<dyn ScriptSource>,
}

/// The alarm of a page without scripts: nothing ever runs.
struct NoAlarm;

impl ScriptAlarm for NoAlarm {
    fn start(&self, _limit: Duration, _terminator: &gosub_interface::script::ScriptTerminator) {}
    fn stop(&self) {}
}

pub(crate) struct RendererPage<C: RenderConfiguration> {
    pub(super) state: DocumentState<C>,
    shipper: Arc<TileShipper>,
    scripts: InlinePage,
    base_url: Option<Url>,
    title: Option<String>,
    favicon: Option<String>,
    /// The page's hit-test geometry, as last laid out.
    hit_regions: Vec<HitRegion>,
    /// What the parse took, for the first pass to report.
    parsed_in: Option<Duration>,
    /// What the parse and the first cascade could not use, for the first pass to carry.
    diagnostics: Option<crate::engine::diagnostics::PageDiagnostics>,
    /// A script changed the page since it was last drawn: see [`PageSummary::stale`].
    stale: bool,
    /// The focused element the broker was last told of.
    told_focus: Option<NodeId>,
}

/// The tab's media as overrides of every preference: a renderer has no settings of its own.
fn overrides_of(media: &MediaPrefs) -> MediaOverrides {
    MediaOverrides {
        media_type: Some(media.media_type),
        color_scheme: Some(media.color_scheme),
        reduced_motion: Some(media.reduced_motion),
        contrast: Some(media.contrast),
        forced_colors: Some(media.forced_colors),
    }
}

fn viewport_of(width: f64, height: f64) -> Viewport {
    Viewport::new(0, 0, width.round() as u32, height.round() as u32)
}

impl<C: RenderConfiguration> RendererPage<C> {
    /// Parse `page`, its subresources through `loader`. Nothing is laid out before the first
    /// pass. `scripting` is the document's flag; its scripts run with `scripts`.
    pub fn build(
        page: PageRequest<'_>,
        fonts: Arc<Mutex<dyn FontSystem>>,
        media_store: Arc<MediaStore>,
        loader: Arc<dyn ResourceLoader>,
        scripting: bool,
        scripts: Option<PageScripts>,
    ) -> Self {
        let viewport = viewport_of(page.viewport_width, page.viewport_height);
        let setup = PageSetup {
            settings: PageSettings {
                tile_size: TILE_SIZE,
                // the shipper lets go of tiles
                tile_cache_budget: 0,
                // the broker sends the size the page is laid out at
                mobile_viewport: false,
            },
            preferences: MediaPreferences {
                color_scheme: ColorScheme::Light,
                reduced_motion: ReducedMotion::NoPreference,
            },
            device_viewport: viewport,
            scroll: (0.0, 0.0),
            scroll_scale: 1.0,
            display_scale: Some(page.dpr),
            media_overrides: overrides_of(&page.media),
            dpr_override: page.media.device_pixel_ratio,
            scene_epoch: 0,
        };
        let environment = media_environment(
            setup.preferences,
            &viewport,
            &viewport,
            scripting,
            setup.media_overrides,
            setup.dpr_override,
            page.dpr,
        );
        install_media_environment(environment);

        let (scripts, parser) = match scripts {
            Some(scripts) => {
                let inline = InlinePage::new(scripts.host, scripts.limit, scripts.origin, scripts.alarm);
                // Nothing to fetch inserted scripts with: the host does that on a thread, which
                // a renderer may not start.
                let host = inline.parse_host(scripts.on_error);
                let parser = Html5ParserOptions {
                    scripting_enabled: scripting,
                    stylesheets: None,
                    scripts: Some(crate::html::parse_host::<C>(
                        host,
                        tokio_util::sync::CancellationToken::new(),
                        Some(environment),
                    )),
                    script_sources: Some(scripts.sources),
                };
                (inline, parser)
            }
            None => {
                let none: HostFactory =
                    Box::new(|| Err(unavailable("this tab's document runs no scripts in its renderer")));
                let inline = InlinePage::new(none, Duration::ZERO, Arc::default(), Box::new(NoAlarm));
                let parser = Html5ParserOptions {
                    scripting_enabled: scripting,
                    ..Default::default()
                };
                (inline, parser)
            }
        };

        let started = std::time::Instant::now();
        let base_url = Url::parse(page.page_url).ok();
        let mut stream = ByteStream::from_str(page.html, Encoding::UTF8);
        let mut doc = DocumentBuilderImpl::new_document::<C>(base_url.clone());
        match Html5Parser::<C>::parse_document(&mut stream, &mut doc, Some(parser)) {
            Ok(errors) => doc.set_parse_errors(errors),
            Err(e) => log::warn!("HTML parse of {} stopped early: {e}", page.page_url),
        }
        doc.add_stylesheet(C::CssSystem::load_default_useragent_stylesheet());
        if doc.quirks_mode() == QuirksMode::Quirks {
            if let Some(quirks) = C::CssSystem::load_quirks_useragent_stylesheet() {
                doc.add_stylesheet(quirks);
            }
        }
        // The parser records `<link rel="stylesheet">` and moves on; the sheets are fetched
        // through the broker once it is done and slotted in where the parser found them.
        html::resolve_pending_stylesheets_blocking::<C>(&mut doc, &|url| loader.fetch(url, ResourceKind::Stylesheet));

        let mut deferred_fonts = webfonts::DeferredFonts::default();
        if let Some(base) = &base_url {
            deferred_fonts = webfonts::load_web_fonts_blocking::<C>(
                &doc,
                base,
                &|url| loader.fetch(url, ResourceKind::Font),
                &mut |bytes, family| fonts.lock().register_font(bytes, Some(family)),
            );
            if !deferred_fonts.is_empty() {
                let fonts = Arc::clone(&fonts);
                deferred_fonts = deferred_fonts.fetched_by(
                    Box::new(move |url| loader.fetch(url, ResourceKind::Font)),
                    Box::new(move |bytes, family| fonts.lock().register_font(bytes, Some(family))),
                );
            }
        }
        let parsed_in = Some(started.elapsed());
        let title = crate::html::document_title::<C>(&doc);
        let favicon = base_url
            .as_ref()
            .and_then(|base| crate::html::favicon_url::<C>(&doc, base))
            .map(|url| url.to_string());

        let shipper = Arc::new(TileShipper::new(
            C::forked_tile_rasterizer(Arc::clone(&fonts)),
            Arc::clone(&fonts),
        ));
        let resources = PageResources {
            timing_scope: None,
            rasterizer: Some(Arc::clone(&shipper) as Arc<dyn Rasterable + Send + Sync>),
            // The renderer filter has no `clone`, so the parallel strategy is not merely
            // unwanted here, it is impossible.
            raster_strategy: RasterStrategy::Sequential,
            media_store,
            telemetry_tab: String::new(),
            input: PageInput::default(),
            fallback_font_system: Arc::new(std::sync::OnceLock::from(fonts)),
        };
        let mut state = DocumentState::new(Arc::new(doc), setup, resources);
        state.set_deferred_fonts(deferred_fonts);

        let mut page_state = Self {
            state,
            shipper,
            scripts,
            base_url,
            title,
            favicon,
            hit_regions: Vec::new(),
            parsed_in,
            diagnostics: None,
            stale: false,
            told_focus: None,
        };
        // As the broker hit-tested it, before anything is styled.
        page_state.point_at(page.hovered_node.map(NodeId::from), None);
        page_state
    }

    /// The page's hit-test geometry, as last laid out.
    pub fn hit_regions(&self) -> &[HitRegion] {
        &self.hit_regions
    }

    fn run(&mut self, command: PageCommand) -> PageUpdate {
        self.state.run(command, &mut self.scripts.scripts())
    }

    /// The page's first pass: its first update of the rendering flushes the autofocus
    /// candidates (HTML, "update the rendering"). Also the effect telling the broker, when
    /// focus moved.
    pub fn first_render(&mut self, scroll: (f64, f64), known_tiles: &HashSet<u64>) -> (RenderPass, Option<Effect>) {
        self.shipper.begin(known_tiles);
        self.scroll_to(scroll);
        self.draw(RenderKind::List);
        self.run(PageCommand::FlushAutofocus);
        let focus = self.moved_focus(&[]);
        self.draw(RenderKind::List);
        (self.finish("build", true), focus)
    }

    /// The window around `scroll` (x, y), or the whole page for `None`. Tiles the broker
    /// already holds - from an earlier pass of this page, or (by content hash) from
    /// `known_tiles` - are neither rasterized nor shipped. With a window, tiles that now lie
    /// further than [`EVICT_MARGIN_VIEWPORTS`] from it are given up and reported as evicted.
    pub fn render(&mut self, scroll: Option<(f64, f64)>, known_tiles: &HashSet<u64>) -> RenderPass {
        self.shipper.begin(known_tiles);
        if let Some(scroll) = scroll {
            self.scroll_to(scroll);
        }
        // a script changed it since: the broker takes a whole page for that, not a window
        if !self.stale {
            self.state.raster_dirty = true;
            self.draw(match scroll {
                Some(_) => RenderKind::List,
                None => RenderKind::WholePage,
            });
        }
        self.finish("build", scroll.is_some())
    }

    /// The pointer moved to `node` (a DOM node id, or nothing): repaint what a `:hover` rule
    /// makes of that.
    pub fn hover(&mut self, node: Option<u64>) -> RenderPass {
        self.shipper.begin(&HashSet::new());
        self.point_at(node.map(NodeId::from), None);
        if !self.stale {
            self.draw(RenderKind::List);
        }
        self.finish("hover", true)
    }

    /// The user acted on this page: what that changed, and what it asks of the broker.
    pub fn input(&mut self, scroll: (f64, f64), known_tiles: &HashSet<u64>, event: InputEvent) -> InputPass {
        self.shipper.begin(known_tiles);
        install_media_environment(self.state.media_environment());
        self.scroll_to(scroll);
        // What is pressed is what lies there now; the broker's last word on the hover is of
        // an older layout, or has not come yet.
        if let InputEvent::PointerDown { x, y, .. } | InputEvent::PointerUp { x, y, .. } = event {
            let layers = self.state.active_layer_list().map(|layers| &**layers);
            let (leaf, element) = input::hit_at(layers, self.state.scroll_xy(), x, y);
            self.point_at(leaf, element);
        }
        let effects = match self.run(PageCommand::Input(event)) {
            PageUpdate::Effects { effects, .. } => effects,
            _ => Vec::new(),
        };
        self.draw(RenderKind::List);
        self.finish_input("input", effects)
    }

    /// The viewport changed size or device pixel ratio, or the tab's media did: lay the page
    /// out again and ship the viewport by hash. The one path a window resize takes; nothing
    /// is parsed or fetched again.
    pub fn resize(
        &mut self,
        (width, height): (f64, f64),
        dpr: f64,
        media: MediaPrefs,
        scroll: (f64, f64),
        known_tiles: &HashSet<u64>,
    ) -> InputPass {
        self.shipper.begin(known_tiles);
        self.run(PageCommand::Viewport(viewport_of(width, height)));
        self.run(PageCommand::DevicePixelRatio(media.device_pixel_ratio));
        self.run(PageCommand::Media(overrides_of(&media)));
        self.run(PageCommand::Scale(dpr));
        self.scroll_to(scroll);
        // The broker takes the answer for the whole page, so it is one also when nothing moved.
        self.state.damage.escalate(DamageLevel::Geometry);
        self.draw(RenderKind::Viewport);
        self.finish_input("resize", Vec::new())
    }

    /// Images the page went without have arrived, or a script changed it: ship the window by
    /// hash from a new layout. The DOM stays as the user left it.
    pub fn media_landed(&mut self, scroll: (f64, f64), known_tiles: &HashSet<u64>) -> InputPass {
        self.shipper.begin(known_tiles);
        self.scroll_to(scroll);
        self.run(PageCommand::MediaLanded);
        self.draw(RenderKind::List);
        self.finish_input("media", Vec::new())
    }

    /// Run the timers of the page's scripts that are due, and draw what they changed.
    pub fn wake(&mut self, scroll: (f64, f64), known_tiles: &HashSet<u64>) -> InputPass {
        self.shipper.begin(known_tiles);
        install_media_environment(self.state.media_environment());
        self.scroll_to(scroll);
        let Self { state, scripts, .. } = self;
        scripts.run_timers(&mut |run| {
            state.lend_to_scripts(run);
        });
        self.draw(RenderKind::List);
        self.finish_input("wake", Vec::new())
    }

    /// When the page wants [`Self::wake`] ([`PageSummary::wake_in`]). Rounded up: woken before
    /// its time a timer does not run.
    pub fn wake_in(&self) -> Option<u32> {
        let wait = self.scripts.next_timer()?;
        Some(u32::try_from(wait.as_micros().div_ceil(1000)).unwrap_or(u32::MAX))
    }

    /// Run `source` as a script of the page for at most `limit`. What it changes is not drawn:
    /// see [`Self::is_stale`].
    pub fn execute_script(&mut self, source: &str, limit: Duration) -> Result<serde_json::Value, ScriptError> {
        install_media_environment(self.state.media_environment());
        let result = match self.run(PageCommand::ExecuteScript {
            source: source.to_owned(),
            url: self.base_url.as_ref().map(Url::to_string).unwrap_or_default(),
            limit,
        }) {
            PageUpdate::Script(result) => result,
            _ => Err(unavailable("the page did not answer the script")),
        };
        self.stale |= self.state.damage.level().needs_geometry();
        result
    }

    /// Whether a script changed the page since it was last drawn ([`PageSummary::stale`]).
    pub fn is_stale(&self) -> bool {
        self.stale
    }

    fn scroll_to(&mut self, (x, y): (f64, f64)) {
        self.run(PageCommand::Scroll { x, y });
    }

    /// The pointer is over `leaf`, laid out as `element` where that is known.
    fn point_at(&mut self, leaf: Option<NodeId>, element: Option<LayoutElementId>) {
        let Some(doc) = self.state.document.clone() else {
            return;
        };
        let leaf = leaf.filter(|&node| doc.contains(node));
        let (link, _, cursor, _, policy) = leaf.map_or_else(Default::default, |node| {
            describe_hit::<C>(&doc, node, self.base_url.as_ref())
        });
        self.run(PageCommand::Pointer(Hover {
            leaf,
            element,
            link,
            link_policy: policy.map(Into::into),
            cursor: match cursor {
                HitCursor::Pointer => CursorShape::Pointer,
                HitCursor::Text => CursorShape::Text,
                HitCursor::Resize => CursorShape::Resize,
                HitCursor::Default => CursorShape::Default,
            },
        }));
    }

    /// Render until nothing is owed: a pass that extends the window leaves a repaint for the
    /// next.
    fn draw(&mut self, kind: RenderKind) {
        for _ in 0..3 {
            if self.state.damage.is_none() && !self.state.raster_dirty {
                break;
            }
            if self.state.damage.level().needs_geometry() || self.state.pipeline_cache.is_none() {
                self.shipper.forget_positions();
                self.stale = false;
            }
            self.run(PageCommand::Render(kind));
        }
    }

    /// The effect telling the broker where the focus is, when neither it nor `effects` says so:
    /// a script moved it.
    fn moved_focus(&mut self, effects: &[Effect]) -> Option<Effect> {
        let facts = self.state.facts();
        if std::mem::replace(&mut self.told_focus, facts.focused) == facts.focused {
            return None;
        }
        let told = effects.iter().rev().find_map(|effect| match effect {
            Effect::Focus { focused, editable, .. } => Some((*focused, *editable)),
            _ => None,
        });
        let now = (facts.focused.is_some(), facts.editable);
        (told != Some(now)).then(|| Effect::Focus {
            focused: now.0,
            editable: now.1,
            bounds: facts.focused.and_then(|target| self.state.control_bounds(target)),
        })
    }

    fn finish_input(&mut self, pass_name: &str, mut effects: Vec<Effect>) -> InputPass {
        effects.extend(self.moved_focus(&effects));
        let relayouted = self.state.laid_out.is_some();
        InputPass {
            pass: self.finish(pass_name, true),
            effects,
            relayouted,
        }
    }

    /// Close the pass: what the broker has to be sent, and the facts that go with it. With a
    /// `window`, tiles that drifted out of reach are let go of.
    fn finish(&mut self, pass_name: &str, window: bool) -> RenderPass {
        let (scroll, viewport) = (self.state.scroll_xy(), self.state.viewport);
        let mut nothing = Vec::new();
        let cache = self.state.pipeline_cache.as_mut();
        let scale = cache.as_ref().map_or(1.0, |cache| cache.scale);
        let far = |tile: &BakedTile| {
            window
                && is_far(
                    tile,
                    scale,
                    scroll,
                    (f64::from(viewport.width), f64::from(viewport.height)),
                )
        };
        let shipment = self
            .shipper
            .finish(cache.map_or(&mut nothing, |cache| &mut cache.tiles), far);

        let has_geometry = self.state.laid_out.is_some();
        let mut timings = Vec::new();
        if let Some(parse) = self.parsed_in.take() {
            timings.push(("build.parse".to_owned(), parse));
        }
        if let Some(LaidOut { render_tree, took }) = self.state.laid_out.take() {
            let stage = match (pass_name, render_tree) {
                ("build", Some(render_tree)) => {
                    timings.push(("build.render_tree".to_owned(), render_tree));
                    timings.push(("build.layout".to_owned(), took.saturating_sub(render_tree)));
                    None
                }
                (_, Some(_)) => Some("layout"),
                (_, None) => Some("geometry"),
            };
            timings.extend(stage.map(|stage| (format!("{pass_name}.{stage}"), took)));
            self.note_layout();
        }
        let mut timings: Vec<(String, u64)> = timings
            .into_iter()
            .map(|(name, took)| (name, took.as_micros() as u64))
            .collect();
        timings.extend(draw_timings());

        let mut summary = self.summary();
        summary.has_geometry = has_geometry;
        summary.painted_tiles = shipment.painted_tiles;
        summary.paint_commands = shipment.paint_commands;
        summary.timings_us = timings;
        summary.diagnostics = self.diagnostics.take();
        RenderPass {
            summary,
            tiles: shipment.tiles,
            evicted: shipment.evicted,
        }
    }

    /// The page was laid out: what the broker keeps of that is new.
    fn note_layout(&mut self) {
        let (Some(doc), Some(layers)) = (&self.state.document, self.state.active_layer_list()) else {
            return;
        };
        self.hit_regions = collect_hit_regions::<C>(layers, doc, self.base_url.as_ref());
        self.title = crate::html::document_title::<C>(doc);
        if self.state.content_generation == 1 {
            self.diagnostics = self.state.page_diagnostics();
        }
    }

    /// The page as it was last drawn, as the broker is told of it.
    fn summary(&self) -> PageSummary {
        let layer_order: Vec<u64> = self.state.active_layer_list().map_or_else(Vec::new, |layers| {
            layers.layer_ids.read().iter().map(|id| id.as_u64()).collect()
        });
        let fragment_targets = self.state.frame_fragment_targets();
        PageSummary {
            title: self.title.clone(),
            favicon: self.favicon.clone(),
            page_width: self.state.page_width(),
            page_height: self.state.page_height(),
            layer_count: layer_order.len() as u64,
            layer_order,
            // the broker bounds what it keeps too; this bounds what crosses
            fragment_targets: fragment_targets.map_or_else(Vec::new, |targets| {
                targets.iter().take(MAX_FRAGMENT_TARGETS).cloned().collect()
            }),
            stale: self.stale,
            wake_in: self.wake_in(),
            ..PageSummary::default()
        }
    }

    /// The document.
    #[cfg(test)]
    fn doc(&self) -> Arc<crate::html::EngineDocument<C>> {
        self.state.document.clone().expect("the document")
    }
}

/// Whether a tile lies too far from the viewport to keep.
fn is_far(tile: &BakedTile, scale: f64, (scroll_x, scroll_y): (f64, f64), (vp_w, vp_h): (f64, f64)) -> bool {
    // a viewport-pinned tile is never far from it
    if tile.anchor != TileAnchor::Scroll {
        return false;
    }
    let (top, bottom) = raster_window(scroll_y, vp_h);
    let margin = EVICT_MARGIN_VIEWPORTS * vp_h;
    let (right_edge, bottom_edge) = (
        tile.page_x + f64::from(tile.width) / scale,
        tile.page_y + f64::from(tile.height) / scale,
    );
    if bottom_edge <= top - margin || tile.page_y >= bottom + margin {
        return true;
    }
    // no width yet keeps every column, as the raster window does
    if vp_w <= 0.0 {
        return false;
    }
    let (left, right) = raster_columns(scroll_x, vp_w);
    let margin = EVICT_MARGIN_VIEWPORTS * vp_w;
    right_edge <= left - margin || tile.page_x >= right + margin
}

/// What the stages after layout took since the timing table was last cleared, which a resident
/// renderer does after every request.
fn draw_timings() -> Vec<(String, u64)> {
    let stats = gosub_shared::timing::snapshot_stats();
    let stages = [
        (
            "render.tiling",
            [
                Timing::PipelineTiling,
                Timing::PipelineExtendTiling,
                Timing::PipelineHoverTiling,
            ],
        ),
        (
            "render.paint",
            [
                Timing::PipelinePainting,
                Timing::PipelineExtendPainting,
                Timing::PipelineHoverPainting,
            ],
        ),
        // the one timer of `rasterize_sequential`
        ("render.raster", [Timing::PipelineRasterize; 3]),
    ];
    let took = stages.map(|(name, timings)| {
        let of_stage = stats.iter().filter(|s| s.timing.is_some_and(|t| timings.contains(&t)));
        (name.to_owned(), of_stage.map(|s| s.total_us).sum())
    });
    took.into_iter().filter(|(_, us)| *us > 0).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::events::MouseButton;
    use crate::fork_server::renderer::{render_page, RenderedTile};
    use crate::html::DefaultRenderConfig;
    use crate::net::resource_loader::NoResourceLoader;
    use gosub_css3::media_query::{media_environment, MediaType};
    use gosub_render_pipeline::common::document::pipeline_doc::{GosubDocumentAdapter, PipelineDocument as _};
    use gosub_render_pipeline::layering::layer::LayerList;
    use gosub_render_pipeline::render::backend::PixelFormat;

    type Page = RendererPage<DefaultRenderConfig>;
    type Fonts = <DefaultRenderConfig as RenderConfiguration>::FontSystem;

    /// `html` at https://example.test/, at ratio 1, without the runtime for its scripts.
    fn page(html: &str, (width, height): (f64, f64), scripting: bool) -> Page {
        Page::build(
            PageRequest {
                html,
                page_url: "https://example.test/",
                viewport_width: width,
                viewport_height: height,
                known_tiles: &HashSet::new(),
                hovered_node: None,
                dpr: 1.0,
                media: MediaPrefs::default(),
            },
            Arc::new(Mutex::new(Fonts::default())),
            Arc::new(MediaStore::new()),
            Arc::new(NoResourceLoader),
            scripting,
            None,
        )
    }

    impl Page {
        fn adapter(&self) -> Arc<GosubDocumentAdapter<DefaultRenderConfig>> {
            self.state.document_adapter.clone().expect("a styled page")
        }

        fn layers(&self) -> Arc<LayerList> {
            self.state.active_layer_list().cloned().expect("a laid out page")
        }

        fn rasterize_with(&mut self, rasterizer: Box<dyn Rasterable + Send + Sync>) {
            self.shipper = Arc::new(TileShipper::new(Some(rasterizer), self.state.font_system()));
            self.state.set_rasterizer(
                Arc::clone(&self.shipper) as Arc<dyn Rasterable + Send + Sync>,
                RasterStrategy::Sequential,
            );
        }
    }

    /// The first pass of a page runs autofocus and tells the broker where focus went; a
    /// fragment that indicates an element keeps it from running.
    #[test]
    fn a_page_autofocuses_and_says_so() {
        let build = |page_url: &str| {
            Page::build(
                PageRequest {
                    html: "<!DOCTYPE html><p id=\"p\">x</p><input id=\"i\" autofocus>",
                    page_url,
                    viewport_width: 800.0,
                    viewport_height: 600.0,
                    known_tiles: &HashSet::new(),
                    hovered_node: None,
                    dpr: 1.0,
                    media: MediaPrefs::default(),
                },
                Arc::new(Mutex::new(Fonts::default())),
                Arc::new(MediaStore::new()),
                Arc::new(NoResourceLoader),
                true,
                None,
            )
        };
        let mut page = build("https://example.test/");
        let (_, effect) = page.first_render((0.0, 0.0), &HashSet::new());
        assert!(
            matches!(
                effect,
                Some(Effect::Focus {
                    focused: true,
                    editable: true,
                    bounds: Some(_)
                })
            ),
            "{effect:?}"
        );
        assert_eq!(page.state.focused_node(), page.doc().node_by_named_id("i"));

        let mut page = build("https://example.test/#p");
        assert!(page.first_render((0.0, 0.0), &HashSet::new()).1.is_none());
        assert_eq!(page.state.focused_node(), None);
    }

    /// A viewport with no width yet keeps every column; one with a width lets go of what is far
    /// from it, above, below and to the sides.
    #[test]
    fn what_is_far_from_the_viewport() {
        let at = |page_x: f64, page_y: f64| BakedTile {
            page_x,
            page_y,
            width: 256,
            height: 256,
            layer_id: 0,
            format: PixelFormat::PreMulArgb32,
            pixels: gosub_render_pipeline::common::texture::TilePixels::Cpu(bytes::Bytes::new()),
            opacity: 1.0,
            anchor: TileAnchor::Scroll,
        };
        let far = |tile: &BakedTile, width: f64| is_far(tile, 1.0, (0.0, 0.0), (width, 600.0));
        assert!(!far(&at(256.0, 0.0), 0.0));
        assert!(!far(&at(100_000.0, 0.0), 0.0));
        assert!(!far(&at(256.0, 0.0), 800.0));
        assert!(far(&at(100_000.0, 0.0), 800.0));
        assert!(far(&at(0.0, 100_000.0), 800.0));
        assert!(!far(
            &BakedTile {
                anchor: TileAnchor::Fixed,
                ..at(0.0, 100_000.0)
            },
            800.0
        ));
    }

    /// A resize that brings another ratio override lays the retained page out under it, at the
    /// same raster ratio.
    #[test]
    fn a_resize_with_another_ratio_override_restyles_the_retained_page() {
        let known = HashSet::new();
        let mut page = page(
            "<html><head><style>body { margin: 0 } #box { height: 100px } \
                       @media (min-resolution: 1.5dppx) { #box { height: 1000px } }</style></head>\
                       <body><div id=\"box\"></div></body></html>",
            (800.0, 50.0),
            true,
        );
        assert_eq!(page.render(Some((0.0, 0.0)), &known).summary.page_height, 100.0);

        let hidpi = MediaPrefs {
            device_pixel_ratio: Some(1.5),
            ..MediaPrefs::default()
        };
        let out = page.resize((800.0, 50.0), 1.0, hidpi, (0.0, 0.0), &known);
        assert_eq!(out.pass.summary.page_height, 1000.0, "laid out at 1.5");
        let out = page.resize((800.0, 50.0), 1.0, MediaPrefs::default(), (0.0, 0.0), &known);
        assert_eq!(out.pass.summary.page_height, 100.0, "and at the request's 1 again");
    }

    /// A resize that brings other media lays the retained page out under them: a tab's media
    /// overrides changed while its renderer holds the page.
    #[test]
    fn a_resize_with_other_media_restyles_the_retained_page() {
        let known = HashSet::new();
        let mut page = page(
            "<html><head><style>body { margin: 0 } #box { height: 100px } \
                       @media print { #box { height: 1000px } }</style></head>\
                       <body><div id=\"box\"></div></body></html>",
            (800.0, 50.0),
            true,
        );
        assert_eq!(page.render(Some((0.0, 0.0)), &known).summary.page_height, 100.0);

        let print = MediaPrefs {
            media_type: MediaType::Print,
            ..MediaPrefs::default()
        };
        let out = page.resize((800.0, 50.0), 1.0, print, (0.0, 0.0), &known);
        assert_eq!(out.pass.summary.page_height, 1000.0, "laid out for print");
        let out = page.resize((800.0, 50.0), 1.0, MediaPrefs::default(), (0.0, 0.0), &known);
        assert_eq!(out.pass.summary.page_height, 100.0, "and for the screen again");
    }

    /// A renderer reports the page's parse errors and dropped CSS with its first pass, the
    /// broker having parsed nothing of the page; later passes of the same page do not repeat it.
    #[test]
    fn the_first_pass_carries_the_pages_diagnostics() {
        let known = HashSet::new();
        let mut page = page(
            "<html><head><style>a { dsiplay: block }</style></head><body><a>x</a></body></html>",
            (800.0, 600.0),
            true,
        );

        let first = page
            .render(Some((0.0, 0.0)), &known)
            .summary
            .diagnostics
            .expect("with the first pass");
        assert_eq!(first.html_error_count, 1, "no doctype: {first:?}");
        assert!(
            first.css_dropped.iter().any(|dropped| dropped.subject == "dsiplay"),
            "{first:?}"
        );
        assert!(
            page.render(Some((0.0, 0.0)), &known).summary.diagnostics.is_none(),
            "only once"
        );
    }

    /// Moving focus restyles both controls with the new focus: `:focus` leaves the one that lost
    /// it and lands on the one that got it, and a pass afterwards keeps it that way.
    #[test]
    fn moving_focus_restyles_both_controls() {
        use gosub_interface::style::Color;
        let known = HashSet::new();
        let mut page = page(
            "<!DOCTYPE html><style>input:focus { color: rgb(255, 0, 0) }</style>\
<input id=\"a\"><input id=\"b\">",
            (800.0, 600.0),
            true,
        );
        page.render(Some((0.0, 0.0)), &known);
        let a = page.doc().node_by_named_id("a").expect("input a");
        let b = page.doc().node_by_named_id("b").expect("input b");
        let red = |page: &Page, id| page.adapter().computed_style(id).inherited.color == Color::rgba(255, 0, 0, 255);

        assert!(crate::engine::input::with_input(&mut page.state, |input, host| input.set_focus(host, Some(a), true)));
        page.render(Some((0.0, 0.0)), &known);
        assert!(red(&page, a) && !red(&page, b), "after a pass");

        assert!(crate::engine::input::with_input(&mut page.state, |input, host| input.set_focus(host, Some(b), true)));
        page.render(Some((0.0, 0.0)), &known);
        assert!(!red(&page, a) && red(&page, b), "after a pass");
    }

    /// A hover restyles under the scripting flag of its own document, whatever page the
    /// renderer loaded since.
    #[test]
    fn a_hover_restyles_with_the_scripting_of_its_document() {
        use gosub_interface::style::Display;
        use gosub_render_pipeline::common::document::pipeline_doc::PipelineDocument;
        let build = |scripting_enabled: bool| {
            page(
                "<!DOCTYPE html><body><noscript id=\"n\"><p id=\"p\">fallback</p></noscript>",
                (800.0, 600.0),
                scripting_enabled,
            )
        };

        let mut without = build(false);
        without.render(Some((0.0, 0.0)), &HashSet::new());
        let noscript = without.doc().node_by_named_id("n").expect("the noscript element");
        let fallback = without.doc().node_by_named_id("p").expect("its paragraph");
        assert_ne!(
            without.adapter().computed_style(noscript).box_group.display,
            Display::None
        );

        // another tab's page, with scripting
        let _with = build(true);

        without.hover(Some(fallback.into()));
        assert_ne!(
            without.adapter().computed_style(noscript).box_group.display,
            Display::None
        );
    }

    /// A resize at the same size with another colour scheme restyles a page whose only use of
    /// the scheme is `light-dark()`, which no `@media` condition flags.
    #[test]
    fn a_resize_with_another_scheme_restyles_light_dark() {
        use gosub_interface::style::Color;
        let known = HashSet::new();
        let mut page = page(
            "<!DOCTYPE html><style>#t { color: light-dark(rgb(1, 2, 3), rgb(4, 5, 6)) }</style>\
                       <p id=\"t\">x</p>",
            (800.0, 600.0),
            true,
        );
        page.render(Some((0.0, 0.0)), &known);
        let color = |page: &Page| {
            let t = page.doc().node_by_named_id("t").expect("#t");
            page.adapter().computed_style(t).inherited.color
        };
        assert_eq!(color(&page), Color::rgba(1, 2, 3, 255));

        let dark = MediaPrefs {
            color_scheme: ColorScheme::Dark,
            ..MediaPrefs::default()
        };
        page.resize((800.0, 600.0), 1.0, dark, (0.0, 0.0), &known);
        assert_eq!(color(&page), Color::rgba(4, 5, 6, 255), "dark");
        assert!(gosub_render_pipeline::common::theme::is_dark());
        page.resize((800.0, 600.0), 1.0, MediaPrefs::default(), (0.0, 0.0), &known);
        assert_eq!(color(&page), Color::rgba(1, 2, 3, 255), "light again");
        assert!(!gosub_render_pipeline::common::theme::is_dark());
    }

    /// A one-shot render (a fork server's child, an exec'd renderer) lays the page out under the
    /// media its request carries.
    #[test]
    fn a_one_shot_render_answers_the_requests_media() {
        let known = HashSet::new();
        let height = |media: MediaPrefs| {
            let (summary, _, _) = render_page::<DefaultRenderConfig>(
                PageRequest {
                    html: "<html><head><style>body { margin: 0 } #box { height: 100px } \
                           @media print { #box { height: 1000px } }</style></head>\
                           <body><div id=\"box\"></div></body></html>",
                    page_url: "https://example.test/",
                    viewport_width: 800.0,
                    viewport_height: 50.0,
                    known_tiles: &known,
                    hovered_node: None,
                    dpr: 1.0,
                    media,
                },
                Arc::new(Mutex::new(Fonts::default())),
                Arc::new(gosub_render_pipeline::common::media::MediaStore::new()),
                Arc::new(crate::net::resource_loader::NoResourceLoader),
            );
            summary.page_height
        };
        let print = MediaPrefs {
            media_type: MediaType::Print,
            ..MediaPrefs::default()
        };
        assert_eq!(height(print), 1000.0);
        assert_eq!(height(MediaPrefs::default()), 100.0);
    }

    /// So does a focus change, which restyles without a layout.
    #[test]
    fn a_focus_change_restyles_with_the_scripting_of_its_document() {
        use gosub_interface::style::Color;
        use gosub_render_pipeline::common::document::pipeline_doc::PipelineDocument;
        let build = |scripting_enabled: bool| {
            page(
                "<!DOCTYPE html><style>@media (scripting: none) { input { color: red } }</style><body><input id=\"p\">",
                (800.0, 600.0),
                scripting_enabled,
            )
        };

        let mut without = build(false);
        without.render(Some((0.0, 0.0)), &HashSet::new());
        let field = without.doc().node_by_named_id("p").expect("the field");
        let red = |page: &Page| page.adapter().computed_style(field).inherited.color == Color::rgba(255, 0, 0, 255);
        assert!(red(&without));

        // another tab's page, with scripting
        let _with = build(true);

        without.input(
            (0.0, 0.0),
            &HashSet::new(),
            InputEvent::KeyDown {
                key: "Tab".into(),
                modifiers: 0,
            },
        );
        assert_eq!(without.state.focused_node(), Some(field));
        assert!(red(&without), "restyled as a page with scripting");
    }

    /// A click on a page scrolled sideways hits what is under the pointer there, and the
    /// focused control's bounds come back in viewport coordinates.
    #[test]
    fn input_on_a_page_scrolled_sideways() {
        let known = HashSet::new();
        let mut page = page(
            "<!DOCTYPE html><body style=\"margin:0\"><div style=\"width:4000px;height:50px\"></div>\
<input id=\"i\" style=\"position:absolute;left:2000px;top:0;width:100px;height:40px\"></body>",
            (800.0, 600.0),
            true,
        );
        page.render(Some((1900.0, 0.0)), &known);

        let out = page.input(
            (1900.0, 0.0),
            &known,
            InputEvent::PointerDown {
                x: 150.0,
                y: 20.0,
                button: MouseButton::Left,
            },
        );
        assert_eq!(page.state.focused_node(), page.doc().node_by_named_id("i"));
        let bounds = out.effects.iter().find_map(|effect| match effect {
            Effect::Focus { bounds, .. } => *bounds,
            _ => None,
        });
        let bounds = bounds.expect("a focus effect with bounds");
        assert!((bounds.x - 100.0).abs() < 1.0, "{bounds:?}");
    }

    /// A scaled control is hit, and reports its bounds and hit region, where it shows.
    #[test]
    fn a_scaled_control_is_where_it_shows() {
        let known = HashSet::new();
        let mut page = page("<!DOCTYPE html><body style=\"margin:0\">\
<input id=\"i\" style=\"box-sizing:border-box;width:100px;height:40px;transform:scale(2);transform-origin:0 0\"></body>", (800.0, 600.0), true);
        page.render(Some((0.0, 0.0)), &known);
        let input = page.doc().node_by_named_id("i");

        let region = page
            .hit_regions()
            .iter()
            .find(|r| Some(NodeId::from(r.node_id)) == input)
            .expect("a hit region for the input");
        assert!((region.width - 200.0).abs() < 1.0, "{region:?}");
        assert!((region.height - 80.0).abs() < 1.0, "{region:?}");

        let out = page.input(
            (0.0, 0.0),
            &known,
            InputEvent::PointerDown {
                x: 180.0,
                y: 70.0,
                button: MouseButton::Left,
            },
        );
        assert_eq!(page.state.focused_node(), input);
        let bounds = out.effects.iter().find_map(|effect| match effect {
            Effect::Focus { bounds, .. } => *bounds,
            _ => None,
        });
        let bounds = bounds.expect("a focus effect with bounds");
        assert!((bounds.width - 200.0).abs() < 1.0, "{bounds:?}");
    }

    /// A page-scrolling key nothing on the page takes goes back to the broker to scroll with,
    /// also with a link focused; a focused text field keeps it.
    #[test]
    fn a_scroll_key_the_page_does_not_take_goes_back() {
        let known = HashSet::new();
        let mut page = page(
            "<!DOCTYPE html><body style=\"margin:0\"><a id=\"a\" href=\"/x\">x</a>\
<input id=\"i\" style=\"display:block;width:100px;height:40px\"></body>",
            (800.0, 600.0),
            true,
        );
        page.render(Some((0.0, 0.0)), &known);
        let arrow = |page: &mut Page, key: &str| {
            let out = page.input(
                (0.0, 0.0),
                &known,
                InputEvent::KeyDown {
                    key: key.into(),
                    modifiers: 0,
                },
            );
            out.effects.iter().any(|effect| matches!(effect, Effect::KeyNotTaken))
        };

        assert!(arrow(&mut page, "ArrowDown"));
        // Tab to the link: focused, nothing editable.
        assert!(!arrow(&mut page, "Tab"));
        assert_eq!(page.state.focused_node(), page.doc().node_by_named_id("a"));
        assert!(arrow(&mut page, "PageDown"));
        // On to the field, which keeps the keys.
        assert!(!arrow(&mut page, "Tab"));
        assert!(!arrow(&mut page, "ArrowDown"));
    }

    /// A key typed into a laid-out field repaints it with the new value, without a re-layout.
    #[test]
    fn a_retained_page_paints_what_was_typed() {
        let known = HashSet::new();
        let mut page = page(
            "<!DOCTYPE html><body style=\"margin:0\"><input id=\"i\" value=\"ab\" \
style=\"width:100px;height:40px\"></body>",
            (800.0, 600.0),
            true,
        );
        page.render(Some((0.0, 0.0)), &known);
        page.input(
            (0.0, 0.0),
            &known,
            InputEvent::PointerDown {
                x: 50.0,
                y: 20.0,
                button: MouseButton::Left,
            },
        );
        let node = page.doc().node_by_named_id("i").expect("the field");
        let layer_list = Arc::clone(&page.layers());

        page.input(
            (0.0, 0.0),
            &known,
            InputEvent::KeyDown {
                key: "c".into(),
                modifiers: 0,
            },
        );

        assert!(
            Arc::ptr_eq(&layer_list, &page.layers()),
            "typing does not lay out again"
        );
        let painted = page.adapter().interaction();
        assert_eq!(painted.control_edit_state(node).map(|s| s.value.as_str()), Some("abc"));
    }

    /// A submit the form's constraints stop is reported to the broker, not navigated, and the
    /// control it stopped at has the focus.
    #[test]
    fn a_retained_page_reports_an_invalid_form() {
        let known = HashSet::new();
        let mut page = page(
            "<!DOCTYPE html><body style=\"margin:0\"><form action=\"/go\">\
<input id=\"f\" required style=\"display:block;box-sizing:border-box;width:100px;height:40px\">\
<button style=\"display:block;width:100px;height:40px\">go</button></form></body>",
            (800.0, 600.0),
            true,
        );
        page.render(Some((0.0, 0.0)), &known);
        let mut effects = Vec::new();
        for event in [
            InputEvent::PointerDown {
                x: 50.0,
                y: 60.0,
                button: MouseButton::Left,
            },
            InputEvent::PointerUp {
                x: 50.0,
                y: 60.0,
                button: MouseButton::Left,
            },
        ] {
            effects.extend(page.input((0.0, 0.0), &known, event).effects);
        }
        assert!(
            !effects.iter().any(|e| matches!(e, Effect::Navigate { .. })),
            "{effects:?}"
        );
        let invalid: Vec<_> = effects
            .iter()
            .filter_map(|e| match e {
                Effect::Invalid { bounds, message, .. } => Some((bounds.y, bounds.height, message.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(invalid, vec![(0.0, 40.0, "Please fill out this field.")]);
        // The focus the report moved comes first.
        let focus = effects
            .iter()
            .rposition(|e| matches!(e, Effect::Focus { editable: true, .. }));
        let report = effects.iter().position(|e| matches!(e, Effect::Invalid { .. }));
        assert!(focus.is_some_and(|focus| Some(focus) < report), "{effects:?}");
        assert_eq!(page.state.focused_node(), page.doc().node_by_named_id("f"));
    }

    /// The broker's deferred loader for one image: "not yet" until it has landed.
    #[derive(Debug)]
    struct Landing {
        landed: std::sync::atomic::AtomicBool,
        png: Vec<u8>,
    }

    impl crate::net::resource_loader::ResourceLoader for Landing {
        fn load(
            &self,
            _url: &Url,
            _kind: ResourceKind,
        ) -> Result<crate::net::resource_loader::LoadedResource, crate::net::resource_loader::LoadError> {
            if !self.landed.load(std::sync::atomic::Ordering::Acquire) {
                return Err(crate::net::resource_loader::LoadError::Pending);
            }
            Ok(crate::net::resource_loader::LoadedResource {
                status: 200,
                content_type: Some("image/png".into()),
                body: self.png.clone().into(),
                final_url: None,
                opaque: false,
            })
        }
    }

    /// Fills every tile, so a pass ships what it rasterized.
    struct Solid;

    impl Rasterable for Solid {
        fn rasterize(
            &self,
            tile: &gosub_render_pipeline::tiler::Tile,
            _scale: f64,
            store: &mut gosub_render_pipeline::common::texture_store::TextureStore,
            _media: &gosub_render_pipeline::common::media::MediaStore,
        ) -> Option<gosub_render_pipeline::common::texture::TextureId> {
            let (w, h) = (tile.rect.width as usize, tile.rect.height as usize);
            Some(store.add(
                w,
                h,
                vec![0xFF; w * h * 4],
                gosub_render_pipeline::render::backend::PixelFormat::PreMulArgb32,
            ))
        }
    }

    /// Sizes each tile as the CPU rasterizers do at the scale it is given, and keeps the scale.
    struct ScaleRecorder(Arc<Mutex<Vec<f64>>>);

    impl Rasterable for ScaleRecorder {
        fn rasterize(
            &self,
            tile: &gosub_render_pipeline::tiler::Tile,
            scale: f64,
            store: &mut gosub_render_pipeline::common::texture_store::TextureStore,
            _media: &gosub_render_pipeline::common::media::MediaStore,
        ) -> Option<gosub_render_pipeline::common::texture::TextureId> {
            self.0.lock().push(scale);
            let r = tile.rect;
            let (_, _, w, h) =
                gosub_render_pipeline::render::backend::tile_device_rect(r.x, r.y, r.width, r.height, scale);
            let (w, h) = (w as usize, h as usize);
            Some(store.add(
                w,
                h,
                vec![0xFF; w * h * 4],
                gosub_render_pipeline::render::backend::PixelFormat::PreMulArgb32,
            ))
        }
    }

    /// A renderer draws a page's tiles at the scale the broker sent for its tab, which need not
    /// be a whole number, and at the new one a resize brings.
    #[test]
    fn tiles_are_drawn_at_the_tabs_scale() {
        let (mut page, _) = page_at("<!DOCTYPE html><body style=\"margin:0\">text</body>", 1.5);
        let scales = Arc::new(Mutex::new(Vec::new()));
        page.rasterize_with(Box::new(ScaleRecorder(Arc::clone(&scales))));
        let widths = |pass: &RenderPass| -> Vec<u32> {
            pass.tiles
                .iter()
                .filter_map(|tile| match tile {
                    RenderedTile::Fresh { tile, .. } if tile.page_y == 0.0 => Some(tile.width),
                    _ => None,
                })
                .collect()
        };
        let first = page.render(Some((0.0, 0.0)), &HashSet::new());
        assert!(!scales.lock().is_empty());
        assert!(scales.lock().iter().all(|&s| s == 1.5), "{:?}", scales.lock());
        assert!(widths(&first).contains(&384), "{:?}", widths(&first));
        assert_eq!(media_environment().device_pixel_ratio, 1.5);

        scales.lock().clear();
        let out = page.resize((800.0, 600.0), 1.1, MediaPrefs::default(), (0.0, 0.0), &HashSet::new());
        assert!(scales.lock().iter().all(|&s| s == 1.1), "{:?}", scales.lock());
        assert!(widths(&out.pass).contains(&281), "{:?}", widths(&out.pass));
    }

    /// Tiles the broker kept from a render at 2 are not the tiles of the same page at 1, though a
    /// box on whole CSS px paints the same commands at both: a resize to 1 that names them all
    /// draws every tile again, at 256 px, and ships none as unchanged.
    #[test]
    fn tiles_kept_at_another_scale_are_drawn_again() {
        let (mut page, _) = page_at(
            "<!DOCTYPE html><body style=\"margin:0\"><div style=\"width:512px;height:256px;background:red\"></div></body>",
            2.0,
        );
        page.rasterize_with(Box::new(ScaleRecorder(Default::default())));
        let first = page.render(Some((0.0, 0.0)), &HashSet::new());
        let kept: HashSet<u64> = first
            .tiles
            .iter()
            .map(|tile| match tile {
                RenderedTile::Fresh { hash, .. } | RenderedTile::Unchanged { hash, .. } => *hash,
            })
            .collect();
        assert!(!kept.is_empty());

        let out = page.resize((800.0, 600.0), 1.0, MediaPrefs::default(), (0.0, 0.0), &kept);
        let unchanged = out
            .pass
            .tiles
            .iter()
            .filter(|tile| matches!(tile, RenderedTile::Unchanged { .. }))
            .count();
        assert_eq!(unchanged, 0);
        assert!(out.pass.tiles.iter().any(|tile| matches!(
            tile,
            RenderedTile::Fresh { tile, .. } if tile.page_y == 0.0 && tile.width == 256
        )));
    }

    /// At 1.1 the tile at page x 512 starts at device px 563, CSS 511.82. A link 511.9 px wide
    /// paints into that column, so a hover on it ships that tile again; at 1 it does not.
    #[test]
    fn a_hover_repaints_the_tile_whose_first_column_it_reaches() {
        let shipped = |scale: f64| {
            let (mut page, _) = page_at(
                "<!DOCTYPE html><style>a:hover { background: red }</style><body style=\"margin:0\">\
                 <a id=\"l\" href=\"https://example.com\" style=\"display:block;width:511.9px;height:100px\">x</a></body>",
                scale,
            );
            page.rasterize_with(Box::new(ScaleRecorder(Default::default())));
            page.render(Some((0.0, 0.0)), &HashSet::new());
            let link = page.doc().node_by_named_id("l").expect("#l");
            let pass = page.hover(Some(link.into()));
            let mut xs: Vec<f64> = pass
                .tiles
                .iter()
                .filter_map(|tile| match tile {
                    RenderedTile::Fresh { tile, .. } if tile.page_y == 0.0 => Some(tile.page_x),
                    _ => None,
                })
                .collect();
            xs.sort_by(f64::total_cmp);
            xs
        };
        assert_eq!(shipped(1.1), vec![0.0, 256.0, 512.0]);
        assert_eq!(shipped(1.0), vec![0.0, 256.0]);
    }

    /// Ten boxes with a `hairline` border top and bottom: a device pixel each, so the page is
    /// 20 px tall at ratio 1 and 10 at ratio 2.
    const HAIRLINES: &str = "<!DOCTYPE html><body style=\"margin:0\"><style>div { border-top: hairline solid; \
        border-bottom: hairline solid }</style><div></div><div></div><div></div><div></div><div></div>\
        <div></div><div></div><div></div><div></div><div></div></body>";

    /// A zoom that changes nothing but the ratio the page sees styles it again: `hairline` comes
    /// out as on a page built at the new ratio, though no media query flips. Also when the
    /// ratio is the one the request carries, apart from a raster scale held to 4.
    #[test]
    fn a_ratio_change_alone_styles_the_page_again() {
        let height = |pass: &RenderPass| pass.summary.page_height;
        let (mut at_two, _) = page_at(HAIRLINES, 2.0);
        let built_at_two = height(&at_two.render(Some((0.0, 0.0)), &HashSet::new()));
        let (mut at_one, _) = page_at(HAIRLINES, 1.0);
        let built_at_one = height(&at_one.render(Some((0.0, 0.0)), &HashSet::new()));
        assert_ne!(built_at_one, built_at_two);

        let resized = at_one.resize((800.0, 600.0), 2.0, MediaPrefs::default(), (0.0, 0.0), &HashSet::new());
        assert_eq!(height(&resized.pass), built_at_two);

        let (mut at_six, _) = page_at(HAIRLINES, 6.0);
        let built_at_six = height(&at_six.render(Some((0.0, 0.0)), &HashSet::new()));
        let six = MediaPrefs {
            device_pixel_ratio: Some(6.0),
            ..MediaPrefs::default()
        };
        let resized = at_two.resize((800.0, 600.0), 4.0, six, (0.0, 0.0), &HashSet::new());
        assert_eq!(height(&resized.pass), built_at_six);
        assert_eq!(media_environment().device_pixel_ratio, 6.0);
    }

    /// `html` built as a renderer builds it, its images still on their way.
    fn page_waiting_for_an_image(html: &str) -> (Page, Arc<Landing>) {
        page_at(html, 1.0)
    }

    /// As [`page_waiting_for_an_image`], drawn at `dpr`.
    fn page_at(html: &str, dpr: f64) -> (Page, Arc<Landing>) {
        use crate::net::resource_loader::{LoaderMediaSource, ResourceLoader};

        let mut png = Vec::new();
        image::RgbaImage::from_pixel(10, 400, image::Rgba([200, 0, 0, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .expect("encode");
        let loader = Arc::new(Landing {
            landed: Default::default(),
            png,
        });
        let media_store = Arc::new(gosub_render_pipeline::common::media::MediaStore::new());
        media_store.set_source(Arc::new(LoaderMediaSource::new(
            Arc::clone(&loader) as Arc<dyn ResourceLoader>
        )));
        media_store.set_synchronous_fetch(true);
        let page = Page::build(
            PageRequest {
                html,
                page_url: "https://example.test/",
                viewport_width: 800.0,
                viewport_height: 600.0,
                known_tiles: &HashSet::new(),
                hovered_node: None,
                dpr,
                media: MediaPrefs::default(),
            },
            Arc::new(Mutex::new(Fonts::default())),
            media_store,
            Arc::clone(&loader) as Arc<dyn ResourceLoader>,
            true,
            None,
        );
        (page, loader)
    }

    /// An image that was still on its way when the page was built lands, and the page is laid
    /// out again around it: the focus stays where the user put it, autofocus does not run
    /// again, and the image takes its room.
    #[test]
    fn a_landed_image_keeps_the_users_focus() {
        let (mut page, loader) = page_waiting_for_an_image(
            "<!DOCTYPE html><body style=\"margin:0\"><input id=\"a\" autofocus><input id=\"b\"><br>\
<img src=\"https://example.test/tall.png\"></body>",
        );
        let known = HashSet::new();
        assert!(page.first_render((0.0, 0.0), &known).1.is_some());
        page.render(Some((0.0, 0.0)), &known);
        let before = page.state.page_height();
        let b = page.doc().node_by_named_id("b");
        assert!(crate::engine::input::with_input(&mut page.state, |input, host| input.set_focus(host, b, true)));
        assert!(page.moved_focus(&[]).is_some(), "told with the pass that moved it");

        loader.landed.store(true, std::sync::atomic::Ordering::Release);
        let out = page.media_landed((0.0, 0.0), &known);
        assert!(out.relayouted);
        assert!(out.effects.is_empty(), "{:?}", out.effects);
        assert_eq!(
            page.state.focused_node(),
            b,
            "the focus went back to the autofocus field"
        );
        // It takes the room it would have had from the start: the same page with the image's
        // size fixed in its attributes.
        let (mut fixed, _) = page_waiting_for_an_image(
            "<!DOCTYPE html><body style=\"margin:0\"><input id=\"a\" autofocus><input id=\"b\"><br>\
<img src=\"https://example.test/tall.png\" width=\"10\" height=\"400\"></body>",
        );
        fixed.render(Some((0.0, 0.0)), &known);
        assert!(
            page.state.page_height() > before && (page.state.page_height() - fixed.state.page_height()).abs() < 0.5,
            "the image took no room: {before} -> {}, where {}",
            page.state.page_height(),
            fixed.state.page_height()
        );
    }

    /// An image whose size the page fixed lands without moving a box: its tile still paints
    /// it, so it travels again rather than being taken for the placeholder the broker holds.
    #[test]
    fn a_landed_image_of_fixed_size_is_shipped() {
        let (mut page, loader) = page_waiting_for_an_image(
            "<!DOCTYPE html><body style=\"margin:0\">\
<img src=\"https://example.test/tall.png\" width=\"10\" height=\"400\"></body>",
        );
        let hash = |tile: &RenderedTile| match tile {
            RenderedTile::Fresh { hash, .. } | RenderedTile::Unchanged { hash, .. } => *hash,
        };
        page.rasterize_with(Box::new(Solid));
        let first = page.render(Some((0.0, 0.0)), &HashSet::new());
        let held: HashSet<u64> = first.tiles.iter().map(hash).collect();
        assert!(!held.is_empty());
        let before = page.state.page_height();
        let still_waiting = page.media_landed((0.0, 0.0), &held);
        assert!(
            still_waiting.pass.tiles.iter().all(|tile| held.contains(&hash(tile))),
            "nothing changed yet"
        );

        loader.landed.store(true, std::sync::atomic::Ordering::Release);
        let out = page.media_landed((0.0, 0.0), &held);
        assert_eq!(page.state.page_height(), before, "a fixed size moves nothing");
        assert!(
            out.pass.tiles.iter().any(|tile| !held.contains(&hash(tile))),
            "every tile was taken for one the broker held"
        );
    }

    /// A tile the broker holds of this page is not sent again, and one it kept from an earlier
    /// page goes by its hash alone, without being drawn.
    #[test]
    fn a_tile_the_broker_has_is_not_sent_again() {
        let html = "<!DOCTYPE html><body style=\"margin:0\"><div style=\"height:200px;background:red\"></div>";
        let hash = |tile: &RenderedTile| match tile {
            RenderedTile::Fresh { hash, .. } | RenderedTile::Unchanged { hash, .. } => *hash,
        };
        let mut first = page(html, (800.0, 600.0), true);
        first.rasterize_with(Box::new(Solid));
        let sent = first.render(Some((0.0, 0.0)), &HashSet::new());
        let held: HashSet<u64> = sent.tiles.iter().map(hash).collect();
        assert!(!held.is_empty());
        assert!(sent.tiles.iter().all(|tile| matches!(tile, RenderedTile::Fresh { .. })));

        let again = first.render(Some((0.0, 0.0)), &HashSet::new());
        assert!(again.tiles.is_empty() && again.evicted.is_empty());

        let drawn = Arc::new(Mutex::new(Vec::new()));
        let mut second = page(html, (800.0, 600.0), true);
        second.rasterize_with(Box::new(ScaleRecorder(Arc::clone(&drawn))));
        let sent = second.render(Some((0.0, 0.0)), &held);
        assert_eq!(sent.tiles.iter().map(hash).collect::<HashSet<_>>(), held);
        assert!(sent
            .tiles
            .iter()
            .all(|tile| matches!(tile, RenderedTile::Unchanged { .. })));
        assert!(drawn.lock().is_empty());
    }

    /// A scroll gives up the tiles it left far behind, and sends them again when it is back.
    #[test]
    fn a_scroll_gives_up_what_is_far_behind() {
        let html = "<!DOCTYPE html><body style=\"margin:0\"><div style=\"height:20000px;background:red\"></div>";
        let mut page = page(html, (800.0, 600.0), true);
        page.rasterize_with(Box::new(Solid));
        let at_top = page.render(Some((0.0, 0.0)), &HashSet::new()).tiles.len();
        assert!(at_top > 0);
        assert!(page.render(Some((0.0, 300.0)), &HashSet::new()).evicted.is_empty());
        assert!(!page.render(Some((0.0, 15_000.0)), &HashSet::new()).evicted.is_empty());
        assert!(page.render(Some((0.0, 0.0)), &HashSet::new()).tiles.len() >= at_top);
    }

    /// A page a script changed is not drawn by a scroll or a hover, which answer for a window
    /// of the page as it was: they say so, and the whole page the broker asks for then is new.
    #[test]
    fn a_page_a_script_changed_waits_for_a_whole_pass() {
        let mut page = page("<!DOCTYPE html><p id=\"p\">x</p>", (800.0, 600.0), true);
        page.rasterize_with(Box::new(Solid));
        let known = HashSet::new();
        assert!(!page.render(Some((0.0, 0.0)), &known).summary.stale);
        page.state.damage.escalate(DamageLevel::Geometry);
        page.stale = true;

        let scroll = page.render(Some((0.0, 0.0)), &known);
        assert!(scroll.summary.stale && scroll.tiles.is_empty());
        let node = page.doc().node_by_named_id("p").map(u64::from);
        assert!(page.hover(node).summary.stale);

        let whole = page.media_landed((0.0, 0.0), &known);
        assert!(whole.relayouted && !whole.pass.summary.stale);
        assert!(!whole.pass.tiles.is_empty());
    }

    /// A press that lays the page out again gives its boxes new numbers. What was pressed is
    /// still painted again without its hover when the pointer leaves it.
    #[test]
    fn a_hover_ends_in_the_layout_after_the_press() {
        let known = HashSet::new();
        let (mut page, _) = page_at(
            "<!DOCTYPE html><style>label:hover { background: red } #c:checked + #x { display: none }</style>\
<body style=\"margin:0\"><div style=\"height:200px\"></div>\
<input type=\"checkbox\" id=\"c\" style=\"display:block;width:20px;height:20px;margin:0\">\
<div id=\"x\" style=\"height:40px\"><p>a</p><p>b</p></div>\
<label for=\"c\" style=\"position:absolute;top:0;left:0;width:200px;height:100px\">label</label></body>",
            1.0,
        );
        page.rasterize_with(Box::new(Solid));
        page.render(Some((0.0, 0.0)), &known);
        let (x, y) = (150.0, 80.0);
        let button = MouseButton::Left;
        let down = page.input((0.0, 0.0), &known, InputEvent::PointerDown { x, y, button });
        let button = MouseButton::Left;
        let up = page.input((0.0, 0.0), &known, InputEvent::PointerUp { x, y, button });
        assert!(down.relayouted || up.relayouted);
        assert!(!page.hover(None).tiles.is_empty());
    }

    /// The media and the ratio a page is built with are what its `@media` conditions see.
    #[test]
    fn a_page_is_built_under_the_tabs_media() {
        let build = |device_pixel_ratio: Option<f32>| {
            let media = MediaPrefs {
                media_type: MediaType::Print,
                color_scheme: ColorScheme::Dark,
                reduced_motion: ReducedMotion::Reduce,
                contrast: gosub_css3::media_query::Contrast::More,
                forced_colors: gosub_css3::media_query::ForcedColors::Active,
                device_pixel_ratio,
            };
            Page::build(
                PageRequest {
                    html: "",
                    page_url: "https://example.test/",
                    viewport_width: 800.0,
                    viewport_height: 600.0,
                    known_tiles: &HashSet::new(),
                    hovered_node: None,
                    dpr: 2.0,
                    media,
                },
                Arc::new(Mutex::new(Fonts::default())),
                Arc::new(MediaStore::new()),
                Arc::new(NoResourceLoader),
                true,
                None,
            );
            let env = media_environment();
            assert_eq!(env.media_type, media.media_type);
            assert_eq!(env.color_scheme, media.color_scheme);
            assert_eq!(env.reduced_motion, media.reduced_motion);
            assert_eq!(env.contrast, media.contrast);
            assert_eq!(env.forced_colors, media.forced_colors);
            assert_eq!((env.width, env.height), (800.0, 600.0));
            assert_eq!((env.device_width, env.device_height), (800.0, 600.0));
            env.device_pixel_ratio
        };
        assert_eq!(build(None), 2.0, "the request's without an override");
        assert_eq!(build(Some(1.5)), 1.5);
    }

    /// A script changes the link under a pointer that does not move: a click follows it as it is
    /// now.
    #[test]
    fn a_click_follows_the_link_a_script_changed_under_the_pointer() {
        let (mut page, _) = page_at(
            "<body style='margin:0'><a id=a href='/old' style='display:block;height:100px'>link</a></body>",
            1.0,
        );
        let known = HashSet::new();
        page.render(Some((0.0, 0.0)), &known);
        let (x, y) = (5.0, 5.0);
        let (leaf, _) = input::hit_at(page.state.active_layer_list().map(|l| &**l), (0.0, 0.0), x, y);
        page.hover(leaf.map(Into::into));
        let link = page.doc().node_by_named_id("a").expect("#a");
        script_sets(&mut page, link, "href", "/new");
        let down = page.input(
            (0.0, 0.0),
            &known,
            InputEvent::PointerDown {
                x,
                y,
                button: MouseButton::Left,
            },
        );
        let up = page.input(
            (0.0, 0.0),
            &known,
            InputEvent::PointerUp {
                x,
                y,
                button: MouseButton::Left,
            },
        );
        let followed = down.effects.iter().chain(&up.effects).find_map(|effect| match effect {
            Effect::Navigate { url, .. } => Some(url.as_str()),
            _ => None,
        });
        assert!(followed.is_some_and(|url| url.ends_with("/new")), "{followed:?}");
    }

    /// Set an attribute the way the page's scripts do.
    fn script_sets(page: &mut Page, node: NodeId, name: &str, value: &str) {
        page.state.lend_to_scripts(&mut |lent| {
            let Some(gosub_interface::script::LentDocument::Mut(doc)) = lent.document else {
                panic!("no document to change");
            };
            let doc = doc.downcast_mut::<crate::html::EngineDocument<DefaultRenderConfig>>();
            let doc = doc.expect("the page's document");
            doc.set_attribute(node, name, value);
            doc.note_write();
        });
    }

    /// A script fades an element: its pixels are the ones the broker has, its opacity is not.
    #[test]
    fn a_faded_tile_the_broker_has_says_its_opacity() {
        let style = |opacity: f32| format!("opacity:{opacity};height:100px;background:red");
        let html = format!("<body style='margin:0'><div id=a style='{}'>x</div></body>", style(0.5));
        let (mut page, _) = page_at(&html, 1.0);
        page.rasterize_with(Box::new(Solid));
        let first = page.render(Some((0.0, 0.0)), &HashSet::new());
        let known: HashSet<u64> = first
            .tiles
            .iter()
            .map(|tile| match tile {
                RenderedTile::Fresh { hash, .. } | RenderedTile::Unchanged { hash, .. } => *hash,
            })
            .collect();
        let node = page.doc().node_by_named_id("a").expect("#a");
        script_sets(&mut page, node, "style", &style(0.75));
        let again = page.media_landed((0.0, 0.0), &known).pass;
        assert!(
            again
                .tiles
                .iter()
                .any(|tile| matches!(tile, RenderedTile::Unchanged { opacity, .. } if *opacity == 0.75)),
            "a tile of the element, by its hash"
        );
    }

    /// A script host with a timer that, once due, makes `#a` 2000px high.
    struct TimerHost(Arc<Mutex<Option<Duration>>>);

    impl gosub_interface::script::ScriptHost for TimerHost {
        fn execute_with(
            &mut self,
            _source: &str,
            _origin: &gosub_interface::script::ScriptOrigin,
            _lent: gosub_interface::script::Lent<'_>,
        ) -> Result<gosub_interface::script::ScriptValue, ScriptError> {
            Ok(gosub_interface::script::ScriptValue::Null)
        }

        fn microtask_checkpoint_with(&mut self, _lent: gosub_interface::script::Lent<'_>) -> Result<(), ScriptError> {
            Ok(())
        }

        fn terminator(&self) -> gosub_interface::script::ScriptTerminator {
            gosub_interface::script::ScriptTerminator::noop()
        }

        fn next_timer(&mut self) -> Option<Duration> {
            *self.0.lock()
        }

        fn run_timers_with(&mut self, lent: gosub_interface::script::Lent<'_>) -> Result<(), ScriptError> {
            *self.0.lock() = None;
            if let Some(gosub_interface::script::LentDocument::Mut(doc)) = lent.document {
                let doc = doc.downcast_mut::<crate::html::EngineDocument<DefaultRenderConfig>>();
                let doc = doc.expect("the page's document");
                let node = doc.node_by_named_id("a").expect("#a");
                doc.set_attribute(node, "style", "height:2000px");
                doc.note_write();
            }
            Ok(())
        }
    }

    #[derive(Debug)]
    struct NoSources;

    impl ScriptSource for NoSources {
        fn fetch_blocking(&self, _url: &str) -> Option<gosub_interface::script::FetchedScript> {
            None
        }
    }

    /// The page says when its next timer is due, not too early, and a wake draws what it changed.
    #[test]
    fn a_wake_runs_the_due_timers_and_draws_what_they_changed() {
        let known = HashSet::new();
        let build = |scripts| {
            Page::build(
                PageRequest {
                    html:
                        "<!DOCTYPE html><body style='margin:0'><div id=a style='height:100px'></div><script>1</script>",
                    page_url: "https://example.test/",
                    viewport_width: 800.0,
                    viewport_height: 600.0,
                    known_tiles: &known,
                    hovered_node: None,
                    dpr: 1.0,
                    media: MediaPrefs::default(),
                },
                Arc::new(Mutex::new(Fonts::default())),
                Arc::new(MediaStore::new()),
                Arc::new(NoResourceLoader),
                true,
                scripts,
            )
        };
        let due = Arc::new(Mutex::new(Some(Duration::from_micros(1500))));
        let host = Arc::clone(&due);
        let mut page = build(Some(PageScripts {
            host: Box::new(move || Ok(Box::new(TimerHost(host)) as Box<dyn gosub_interface::script::ScriptHost>)),
            limit: Duration::from_secs(1),
            origin: Arc::default(),
            alarm: Box::new(NoAlarm),
            on_error: Arc::new(|_| {}),
            sources: Arc::new(NoSources),
        }));
        let first = page.first_render((0.0, 0.0), &known).0;
        assert_eq!(first.summary.wake_in, Some(2));
        assert!(!page.wake((0.0, 0.0), &known).relayouted, "nothing is due yet");

        *due.lock() = Some(Duration::ZERO);
        assert_eq!(page.wake_in(), Some(0));
        let out = page.wake((0.0, 0.0), &known);
        assert!(out.relayouted);
        assert_eq!((out.pass.summary.page_height, out.pass.summary.wake_in), (2000.0, None));
        drop(page);

        assert_eq!(build(None).first_render((0.0, 0.0), &known).0.summary.wake_in, None);
    }

    /// An input after a script hid every box lays the page out with nothing left to hit, and says
    /// so.
    #[test]
    fn a_page_that_hid_every_box_answers_with_no_hit_regions() {
        let (mut page, _) = page_waiting_for_an_image(
            "<!DOCTYPE html><html id=h><body style='margin:0'><a href='/a' style='display:block;height:100px'>a</a></body>",
        );
        let known = HashSet::new();
        page.first_render((0.0, 0.0), &known);
        assert!(!page.hit_regions().is_empty());
        assert!(
            !page
                .input((0.0, 0.0), &known, InputEvent::Blur)
                .pass
                .summary
                .has_geometry
        );
        let html = page.doc().node_by_named_id("h").expect("#h");
        script_sets(&mut page, html, "style", "visibility:hidden");
        let out = page.input((0.0, 0.0), &known, InputEvent::Blur);
        assert!(out.pass.summary.has_geometry);
        assert!(page.hit_regions().is_empty());
    }
}
