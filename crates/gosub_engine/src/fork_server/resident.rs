//! The resident renderer: a forked, confined child that stays alive and
//! renders for one tab until it closes or leaves the site.
//!
//! The tab's page is retained after `Navigate` (see
//! [`RendererPage`]), so a `Scroll` only tiles, paints and
//! rasterizes what came into the raster window - no parse, no layout.

use crate::engine::RendererPage;
use crate::fork_server::loader::ForkedResourceLoader;
use crate::fork_server::protocol::{
    Effect, FromRenderer, HitRegion, PageSummary, ScriptReport, TileHeader, ToRenderer,
};
use crate::fork_server::renderer::{self, RenderedTile};
use crate::fork_server::scripts::{page_scripts, Deadlines, Reports};
use crate::html::RenderConfiguration;
use gosub_interface::font_system::FontSystem;
use gosub_ipc::Endpoint;
use parking_lot::Mutex;
use std::collections::HashSet;
use std::os::fd::AsRawFd;
use std::sync::Arc;

/// Decoded media a resident renderer keeps between pages. Above this, a new
/// page starts with an empty media cache; the broker still holds the bytes.
const MEDIA_CACHE_BUDGET: usize = 64 * 1024 * 1024;

/// The longest one request may run before this process ends itself with
/// `SIGALRM`. The broker gives up on a render well before (and replaces the
/// process), but it holds only a socket: nothing on its side can end a
/// renderer spinning in layout, which would otherwise burn a core at its
/// memory limit until the engine exits. Same bound as a one-shot render.
const REQUEST_DEADLINE: std::time::Duration = std::time::Duration::from_secs(120);

/// The longest one input pass may run: a keystroke that takes longer than
/// this on a retained page is a wedged renderer, not a slow one. What the
/// page's listeners take does not count. Re-armed over [`REQUEST_DEADLINE`].
const INPUT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);

/// The longest one may run with its listeners: less than the broker waits for an answer.
const INPUT_IN_ALL: std::time::Duration = std::time::Duration::from_secs(30);
const _: () = assert!(INPUT_IN_ALL.as_secs() < crate::fork_server::client::RESIDENT_REPLY_TIMEOUT.as_secs());

/// This renderer's `ps` name: `renderer-<6 hex>`, drawn once per process.
/// Deliberately not the site or tab: the process list is visible to every
/// user on the machine, and what a renderer renders is not their business.
pub(super) fn comm() -> String {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(|| {
        let id = uuid::Uuid::new_v4().simple().to_string();
        format!("renderer-{}", &id[..6])
    })
    .clone()
}

/// The cmdline to go with [`comm`].
pub(super) fn title() -> String {
    format!("gosub: {}", comm())
}

/// Serve [`ToRenderer`] requests over `link` until told to stop or the link
/// closes. Runs in a forked child that has already confined itself; never
/// returns, since a forked child must leave through `exit_now`.
pub fn serve<C: RenderConfiguration>(
    link: Endpoint,
    fonts: C::FontSystem,
    media_store: Arc<gosub_render_pipeline::common::media::MediaStore>,
    forked_loader: Arc<ForkedResourceLoader>,
    label: &str,
) -> ! {
    // Shared between the loader (mid-render round trips) and the request
    // loop - safe because this process is single-threaded and strictly
    // alternates: nothing else touches the link while a render runs.
    let link = Arc::new(Mutex::new(link));
    forked_loader.connect(Arc::clone(&link));
    let fonts: Arc<Mutex<dyn FontSystem>> = Arc::new(Mutex::new(fonts));
    let _ = label; // the site; the process is named after itself
    let comm = comm();

    // The one page this process renders, and its tab.
    let mut shown: Option<(String, RendererPage<C>)> = None;
    // The media store's partition for the page's document: the store outlives a document, and
    // one document's answer for a URL is not another's.
    let mut partition: Option<u64> = None;
    let reports = Arc::new(Mutex::new(Reports::default()));
    let deadlines = Arc::new(Mutex::new(request_deadlines(REQUEST_DEADLINE, REQUEST_DEADLINE)));
    loop {
        let request = link.lock().recv::<ToRenderer>();
        let request = match request {
            Ok(request) => request,
            // The broker went away (or closed the link on purpose).
            Err(_) => gosub_sandbox::exit_now(0),
        };
        // Armed per request, not per process: a resident lives as long as
        // its tab stays on the site, so only the work in flight is bounded.
        if gosub_sandbox::arm_deadline(REQUEST_DEADLINE).is_err() {
            gosub_sandbox::exit_now(1);
        }
        *deadlines.lock() = request_deadlines(REQUEST_DEADLINE, REQUEST_DEADLINE);
        match request {
            ToRenderer::Shutdown => gosub_sandbox::exit_now(0),
            ToRenderer::CrashForTest => gosub_sandbox::exit_now(139),
            ToRenderer::Audit => {
                let report = gosub_sandbox::audit::run(gosub_sandbox::audit::Role::Renderer, &[]);
                if link.lock().send(&FromRenderer::Audit(report)).is_err() {
                    gosub_sandbox::exit_now(1);
                }
            }
            ToRenderer::Navigate {
                tab,
                html,
                url,
                document,
                viewport_width,
                viewport_height,
                dpr,
                media,
                scroll_x,
                scroll_y,
                known_tiles,
                hovered_node,
                scripts: script_settings,
            } => {
                let _ = &url;
                gosub_sandbox::set_process_title(&comm, &title());
                // A new page: what earlier pages decoded is dead weight past
                // the budget, and this process lives as long as the tab stays on the site.
                media_store.trim(MEDIA_CACHE_BUDGET);
                let document = document_partition(&tab, &url, document);
                // The last document is not shown again: a reload is a new one.
                if let Some(last) = partition.replace(document).filter(|last| *last != document) {
                    media_store.drop_partition(last);
                }
                media_store.set_partition(document);
                let known_tiles: HashSet<u64> = known_tiles.into_iter().collect();
                // The previous page's script host goes first: one script heap per process.
                drop(shown.take());
                let loader = Arc::clone(&forked_loader) as Arc<dyn crate::net::resource_loader::ResourceLoader>;
                let scripts = script_settings
                    .map(|settings| page_scripts::<C>(settings, Arc::clone(&loader), &reports, &deadlines));
                let mut page = RendererPage::<C>::build(
                    renderer::PageRequest {
                        html: &html,
                        page_url: &url,
                        viewport_width,
                        viewport_height,
                        known_tiles: &known_tiles,
                        hovered_node,
                        dpr,
                        media,
                    },
                    Arc::clone(&fonts),
                    Arc::clone(&media_store),
                    loader,
                    script_settings.is_some(),
                    scripts,
                );
                let (pass, focus) = page.first_render((scroll_x, scroll_y), &known_tiles);
                answer(
                    &link,
                    &reports,
                    pass,
                    page.hit_regions().to_vec(),
                    focus.into_iter().collect(),
                );
                shown = Some((tab, page));
            }
            ToRenderer::Input {
                tab,
                scroll_x,
                scroll_y,
                known_tiles,
                event,
            } => {
                let page = page_of(&mut shown, &tab);
                // The page's listeners have their own limit on top of it.
                arm_input_deadline(&deadlines);
                let known: HashSet<u64> = known_tiles.into_iter().collect();
                let (pass, regions, effects) = page.map_or_else(no_page, |page| {
                    let out = page.input((scroll_x, scroll_y), &known, event);
                    // The geometry changed only when the page was laid out again;
                    // the broker keeps the regions it has otherwise.
                    let regions = if out.relayouted {
                        page.hit_regions().to_vec()
                    } else {
                        Vec::new()
                    };
                    (out.pass, regions, out.effects)
                });
                answer(&link, &reports, pass, regions, effects);
            }
            ToRenderer::Resize {
                tab,
                viewport_width,
                viewport_height,
                dpr,
                media,
                scroll_x,
                scroll_y,
                known_tiles,
            } => {
                // Bounded like input: a layout is what it costs.
                arm_input_deadline(&deadlines);
                let known: HashSet<u64> = known_tiles.into_iter().collect();
                let size = (viewport_width, viewport_height);
                let (pass, regions, effects) = page_of(&mut shown, &tab).map_or_else(no_page, |page| {
                    let out = page.resize(size, dpr, media, (scroll_x, scroll_y), &known);
                    (out.pass, page.hit_regions().to_vec(), out.effects)
                });
                answer(&link, &reports, pass, regions, effects);
            }
            ToRenderer::MediaLanded {
                tab,
                scroll_x,
                scroll_y,
                known_tiles,
            } => {
                // Bounded like a resize: the page is laid out again, nothing is parsed.
                arm_input_deadline(&deadlines);
                let known: HashSet<u64> = known_tiles.into_iter().collect();
                let (pass, regions, effects) = page_of(&mut shown, &tab).map_or_else(no_page, |page| {
                    let out = page.media_landed((scroll_x, scroll_y), &known);
                    (out.pass, page.hit_regions().to_vec(), out.effects)
                });
                answer(&link, &reports, pass, regions, effects);
            }
            ToRenderer::Wake {
                tab,
                scroll_x,
                scroll_y,
                known_tiles,
            } => {
                // Bounded like input, the timers by their own limit on top of it.
                arm_input_deadline(&deadlines);
                let known: HashSet<u64> = known_tiles.into_iter().collect();
                let (pass, regions, effects) = page_of(&mut shown, &tab).map_or_else(no_page, |page| {
                    let out = page.wake((scroll_x, scroll_y), &known);
                    let regions = if out.relayouted {
                        page.hit_regions().to_vec()
                    } else {
                        Vec::new()
                    };
                    (out.pass, regions, out.effects)
                });
                answer(&link, &reports, pass, regions, effects);
            }
            ToRenderer::ExecuteScript {
                tab,
                source,
                max_run_ms,
            } => {
                let limit = std::time::Duration::from_millis(max_run_ms);
                // without the page the broker has it loaded again before the next script
                let (mut pass, regions, effects) = no_page();
                if let Some(page) = page_of(&mut shown, &tab) {
                    let result = page.execute_script(&source, limit);
                    reports.lock().answer(result);
                    pass.summary = PageSummary {
                        stale: page.is_stale(),
                        wake_in: page.wake_in(),
                        ..PageSummary::default()
                    };
                }
                answer(&link, &reports, pass, regions, effects);
            }
            // Hit regions are not sent with these two: nothing is laid out again.
            ToRenderer::Scroll {
                tab,
                scroll_x,
                scroll_y,
            } => {
                let pass = page_of(&mut shown, &tab).map_or_else(
                    || no_page().0,
                    |page| page.render(Some((scroll_x, scroll_y)), &HashSet::new()),
                );
                answer(&link, &reports, pass, Vec::new(), Vec::new());
            }
            ToRenderer::Hover { tab, node } => {
                let pass = page_of(&mut shown, &tab).map_or_else(|| no_page().0, |page| page.hover(node));
                answer(&link, &reports, pass, Vec::new(), Vec::new());
            }
        }
        gosub_sandbox::disarm_deadline();
        // The pipeline's timing table is process-global and grows by every
        // timer it records - each with its context, which for an image decode
        // is the source URL, a whole data: URL included. The broker's metrics
        // scrape clears it; nothing scrapes a renderer, so a resident one
        // cleared its own after each request or grew by a page's worth of
        // labels per navigation (measured by `renderer-soak`).
        gosub_shared::timing::reset_stats();
    }
}

/// The media store partition for `tab` showing `url` as `document` (see
/// [`ToRenderer::Navigate`]). A media pass renders the same document again under the same name,
/// so it keeps what the document already loaded; a reload is another document, and loads its
/// images again, as in process.
fn document_partition(tab: &str, url: &str, document: u64) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (tab, url, document).hash(&mut hasher);
    hasher.finish()
}

/// The page, when it is `tab`'s. It is not for a tab that never navigated here.
fn page_of<'a, C: RenderConfiguration>(
    shown: &'a mut Option<(String, RendererPage<C>)>,
    tab: &str,
) -> Option<&'a mut RendererPage<C>> {
    shown.as_mut().filter(|(of, _)| of == tab).map(|(_, page)| page)
}

/// What the broker gets for a tab without a page here: an empty pass that says so, so the
/// exchange still completes.
fn no_page() -> (renderer::RenderPass, Vec<HitRegion>, Vec<Effect>) {
    let pass = renderer::RenderPass {
        summary: PageSummary {
            no_page: true,
            ..PageSummary::default()
        },
        tiles: Vec::new(),
        evicted: Vec::new(),
    };
    (pass, Vec::new(), Vec::new())
}

/// A request that begins now and may take `own` besides its scripts, `in_all` with them.
fn request_deadlines(own: std::time::Duration, in_all: std::time::Duration) -> Deadlines {
    Deadlines::new(std::time::Instant::now(), own, in_all)
}

fn arm_input_deadline(deadlines: &Mutex<Deadlines>) {
    *deadlines.lock() = request_deadlines(INPUT_DEADLINE, INPUT_IN_ALL);
    if gosub_sandbox::arm_deadline(INPUT_DEADLINE).is_err() {
        gosub_sandbox::exit_now(1);
    }
}

/// Answer a request: what the page's scripts reported meanwhile, then the pass. Exits the
/// process when the link is gone.
fn answer(
    link: &Mutex<Endpoint>,
    reports: &Mutex<Reports>,
    pass: renderer::RenderPass,
    hit_regions: Vec<HitRegion>,
    effects: Vec<Effect>,
) {
    let reports = reports.lock().take();
    let mut link = link.lock();
    if !send_script_reports(&mut link, reports)
        || !stream_rendered(
            &mut link,
            &pass.tiles,
            &pass.evicted,
            pass.summary,
            hit_regions,
            effects,
        )
    {
        gosub_sandbox::exit_now(1);
    }
}

/// Stream a render pass out over `link`: evictions first, then every CPU tile
/// sealed into an immutable memfd and sent as header + fd, one at a time (so
/// this process never holds more than one tile fd regardless of page height),
/// then the summary. All of it - memfd_create, ftruncate, mmap, the seals -
/// is in the renderer baseline precisely so a confined renderer can hand off
/// pixels. `false` means the link is gone and the caller should exit.
pub(super) fn stream_rendered(
    link: &mut Endpoint,
    tiles: &[RenderedTile],
    evicted: &[u64],
    summary: PageSummary,
    hit_regions: Vec<HitRegion>,
    effects: Vec<Effect>,
) -> bool {
    if !evicted.is_empty()
        && link
            .send(&FromRenderer::Evict {
                hashes: evicted.to_vec(),
            })
            .is_err()
    {
        return false;
    }
    for tile in tiles {
        let sent = match tile {
            RenderedTile::Unchanged {
                page_x,
                page_y,
                layer_id,
                hash,
                opacity,
                anchor,
            } => link
                .send(&FromRenderer::TileUnchanged(TileHeader {
                    opacity: *opacity,
                    anchor: (*anchor).into(),
                    ..unchanged_header(*page_x, *page_y, *layer_id, *hash)
                }))
                .is_ok(),
            RenderedTile::Fresh { tile, hash } => {
                let gosub_render_pipeline::common::texture::TilePixels::Cpu(bytes) = &tile.pixels else {
                    // GPU handles are process-local and cannot cross; a
                    // forked rasterizer should never produce one.
                    continue;
                };
                let Ok(fd) = gosub_ipc::shm::create_sealed_tile(tile.width, tile.height, |buf| {
                    let n = buf.len().min(bytes.len());
                    buf[..n].copy_from_slice(&bytes[..n]);
                }) else {
                    return false;
                };
                let header = TileHeader {
                    page_x: tile.page_x,
                    page_y: tile.page_y,
                    layer_id: tile.layer_id,
                    width: tile.width,
                    height: tile.height,
                    format: tile.format.into(),
                    content_hash: *hash,
                    opacity: tile.opacity,
                    anchor: tile.anchor.into(),
                };
                link.send(&FromRenderer::Tile(header)).is_ok() && link.tx.send_fd(fd.as_raw_fd()).is_ok()
                // `fd` drops here: SCM_RIGHTS duplicated it onward.
            }
        };
        if !sent {
            return false;
        }
    }
    link.send(&FromRenderer::Rendered {
        summary,
        hit_regions,
        effects,
    })
    .is_ok()
}

/// What the scripts of a request reported, ahead of the answer that closes it. `false`
/// means the link is gone.
fn send_script_reports(link: &mut Endpoint, reports: Vec<ScriptReport>) -> bool {
    reports
        .into_iter()
        .all(|report| link.send(&FromRenderer::Script(report)).is_ok())
}

/// The header for a tile the broker already holds. Its physical dimensions
/// are left at zero deliberately: nothing rasterized them here, and the
/// broker fills them from the pixels it kept.
fn unchanged_header(page_x: f64, page_y: f64, layer_id: u64, hash: u64) -> TileHeader {
    TileHeader {
        page_x,
        page_y,
        layer_id,
        width: 0,
        height: 0,
        format: crate::fork_server::protocol::TileWireFormat::PreMulArgb32,
        content_hash: hash,
        opacity: 1.0,
        anchor: crate::fork_server::protocol::TileWireAnchor::Scroll,
    }
}
