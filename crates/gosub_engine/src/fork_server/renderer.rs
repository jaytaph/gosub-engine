//! The renderer role: what a renderer process makes of a page for the broker.
//!
//! The page itself is [`RendererPage`], the engine's own document code: a one-shot
//! renderer builds one and renders the whole page, a resident renderer keeps it. Here is
//! what is particular to a renderer: the tiles go to the broker instead of staying with
//! the page ([`TileShipper`]), and so does what the broker needs to answer hit tests.

use crate::engine::RendererPage;
use crate::fork_server::protocol::{Effect, HitRegion, MediaPrefs, PageSummary, MAX_HIT_REGIONS};
use crate::html::{EngineDocument, RenderConfiguration};
use crate::net::resource_loader::ResourceLoader;
use gosub_interface::document::Document as _;
use gosub_interface::font_system::FontSystem;
use gosub_render_pipeline::common::media::MediaStore;
use gosub_render_pipeline::common::texture::{Texture, TextureId};
use gosub_render_pipeline::common::texture_store::TextureStore;
use gosub_render_pipeline::layering::layer::LayerList;
use gosub_render_pipeline::rasterizer::{tile_content_hash, BakedTile, Rasterable};
use gosub_render_pipeline::render::backend::{tile_device_rect, PixelFormat};
use gosub_render_pipeline::tile_budget::TilePosKey;
use gosub_render_pipeline::tiler::Tile;
use gosub_shared::node::NodeId;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use url::Url;

/// Tile edge in CSS pixels, matching the engine's default.
pub(crate) const TILE_SIZE: f64 = 256.0;

/// How far (in viewport heights) from the raster window a shipped tile may
/// drift before a retained page lets go of it. Wider than the window's own
/// margin so ordinary back-and-forth scrolling reuses tiles rather than
/// re-shipping them.
pub const EVICT_MARGIN_VIEWPORTS: f64 = 3.0;

/// Parse, style, lay out, layer, tile, paint - and, when the configuration
/// provides a forked rasterizer, rasterize - the whole of `html`, measuring
/// and shaping through `fonts`. Pure compute plus allocation: safe under the
/// strictest renderer filter. Returns the summary and the baked tiles (empty
/// without a rasterizer); sealing them into memfds is the caller's business,
/// since that is transport, not rendering.
pub fn render_page<C: RenderConfiguration>(
    page: PageRequest<'_>,
    fonts: Arc<Mutex<dyn FontSystem>>,
    media_store: Arc<gosub_render_pipeline::common::media::MediaStore>,
    loader: Arc<dyn ResourceLoader>,
) -> (PageSummary, Vec<RenderedTile>, Vec<HitRegion>) {
    let known_tiles = page.known_tiles;
    let mut page = RendererPage::<C>::build(page, fonts, media_store, loader, true, None);
    let pass = page.render(None, known_tiles);
    (pass.summary, pass.tiles, page.hit_regions().to_vec())
}

/// A tile's content hash at the scale it is drawn at. The content hash covers position, layer
/// and paint commands, not the scale, and the same commands drawn at another scale are other
/// pixels: a tile the broker kept from before a zoom is never taken for one drawn after it.
fn scaled_tile_hash(content: u64, scale: f64) -> u64 {
    let mut h = content;
    for b in scale.to_bits().to_le_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(1099511628211);
    }
    h
}

/// What to render: the page, the viewport it is laid out against, and the
/// tiles the broker already holds.
pub struct PageRequest<'a> {
    pub html: &'a str,
    /// Base URL for the page's relative subresource URLs.
    pub page_url: &'a str,
    pub viewport_width: f64,
    pub viewport_height: f64,
    /// Content hashes the broker kept from a previous render; a tile whose
    /// hash is here is neither rasterized nor shipped.
    pub known_tiles: &'a HashSet<u64>,
    /// The DOM node under the pointer, for `:hover` styling.
    pub hovered_node: Option<u64>,
    /// Device px per CSS px the tiles are drawn at and the media preferences
    /// the page is laid out under, applied when it is built; a retained page
    /// keeps them for every later pass.
    pub dpr: f64,
    pub media: MediaPrefs,
}

/// One tile as the renderer decided to handle it, in composite order.
pub enum RenderedTile {
    /// Rasterized here; its pixels must be shipped.
    Fresh { tile: BakedTile, hash: u64 },
    /// The broker already holds this tile's pixels: nothing was rasterized
    /// and nothing travels but the identity and how its layer is composited, which the
    /// hash does not cover. The broker fills the physical dimensions from what it kept -
    /// the renderer never produced them.
    Unchanged {
        page_x: f64,
        page_y: f64,
        layer_id: u64,
        hash: u64,
        opacity: f32,
        anchor: gosub_interface::render::backend::TileAnchor,
    },
}

/// What one render pass produced.
pub struct RenderPass {
    pub summary: PageSummary,
    pub tiles: Vec<RenderedTile>,
    /// Content hashes of tiles the broker held that this page no longer
    /// accounts for.
    pub evicted: Vec<u64>,
}

/// What one input pass produced: the tiles it changed, what it asked of the
/// broker, and whether the page was laid out again (its hit regions are new
/// then).
pub struct InputPass {
    pub pass: RenderPass,
    pub effects: Vec<Effect>,
    pub relayouted: bool,
}

/// The rasterizer of a page whose pixels go to the broker. The page gets textures without
/// pixels, of the right size, and keeps its books on those; what the broker has to be sent
/// waits here until the pass is closed ([`Self::finish`]).
pub(crate) struct TileShipper {
    /// `None` in a configuration that cannot rasterize in a renderer.
    inner: Option<Box<dyn Rasterable + Send + Sync>>,
    fonts: Arc<Mutex<dyn FontSystem>>,
    shipping: Mutex<Shipping>,
}

#[derive(Default)]
struct Shipping {
    /// Hashes of tiles the broker kept from this page or an earlier one.
    known: HashSet<u64>,
    /// What the broker holds of this page once the pass is sent, by tile position.
    held: HashMap<TilePosKey, u64>,
    /// The hashes it held when the pass began.
    held_before: HashSet<u64>,
    outbox: HashMap<TilePosKey, Outgoing>,
    painted_tiles: u64,
    paint_commands: u64,
}

struct Outgoing {
    hash: u64,
    /// `None` when the broker has the pixels.
    texture: Option<Arc<Texture>>,
}

/// What a pass has for the broker.
pub(crate) struct Shipment {
    pub tiles: Vec<RenderedTile>,
    pub evicted: Vec<u64>,
    pub painted_tiles: u64,
    pub paint_commands: u64,
}

impl TileShipper {
    pub fn new(inner: Option<Box<dyn Rasterable + Send + Sync>>, fonts: Arc<Mutex<dyn FontSystem>>) -> Self {
        Self {
            inner,
            fonts,
            shipping: Mutex::default(),
        }
    }

    /// A pass begins; the broker holds the tiles whose hash is in `known`.
    pub fn begin(&self, known: &HashSet<u64>) {
        let mut shipping = self.shipping.lock();
        shipping.known.clone_from(known);
        shipping.held_before = shipping.held.values().copied().collect();
        shipping.painted_tiles = 0;
        shipping.paint_commands = 0;
    }

    /// The page is laid out anew: positions and layers mean nothing across that, so every
    /// tile is told of again, by its hash where the broker has it.
    pub fn forget_positions(&self) {
        self.shipping.lock().held.clear();
    }

    /// The pass is done, with `baked` what the page holds now, in composite order. Tiles
    /// `far` away are let go of, here and in `baked`.
    pub fn finish(&self, baked: &mut Vec<BakedTile>, far: impl Fn(&BakedTile) -> bool) -> Shipment {
        let mut shipping = self.shipping.lock();
        let shipping = &mut *shipping;
        baked.retain(|tile| !far(tile));
        let key = |tile: &BakedTile| (tile.page_x.to_bits(), tile.page_y.to_bits(), tile.layer_id);
        let kept: HashSet<TilePosKey> = baked.iter().map(key).collect();
        shipping.held.retain(|position, _| kept.contains(position));

        let mut tiles = Vec::with_capacity(shipping.outbox.len());
        for tile in &*baked {
            let Some(Outgoing { hash, texture }) = shipping.outbox.remove(&key(tile)) else {
                continue;
            };
            tiles.push(match texture {
                Some(texture) => RenderedTile::Fresh {
                    tile: BakedTile {
                        pixels: texture.pixels.clone(),
                        ..tile.clone()
                    },
                    hash,
                },
                None => RenderedTile::Unchanged {
                    page_x: tile.page_x,
                    page_y: tile.page_y,
                    layer_id: tile.layer_id,
                    hash,
                    opacity: tile.opacity,
                    anchor: tile.anchor,
                },
            });
        }
        shipping.outbox.clear();
        shipping.known.clear();

        let held: HashSet<u64> = shipping.held.values().copied().collect();
        Shipment {
            tiles,
            evicted: shipping.held_before.difference(&held).copied().collect(),
            painted_tiles: shipping.painted_tiles,
            paint_commands: shipping.paint_commands,
        }
    }
}

impl Rasterable for TileShipper {
    /// A tile's hash covers its position, layer and painted content, so the same hash at the
    /// broker means the pixels would come out byte-identical: nothing is rasterized then.
    fn rasterize(
        &self,
        tile: &Tile,
        scale: f64,
        texture_store: &mut TextureStore,
        media_store: &MediaStore,
    ) -> Option<TextureId> {
        let mut shipping = self.shipping.lock();
        shipping.painted_tiles += 1;
        shipping.paint_commands += tile.elements.iter().map(|e| e.paint_commands.len() as u64).sum::<u64>();

        let hash = scaled_tile_hash(tile_content_hash(tile), scale);
        let position = (tile.rect.x.to_bits(), tile.rect.y.to_bits(), tile.layer_id.as_u64());
        let (_, _, width, height) =
            tile_device_rect(tile.rect.x, tile.rect.y, tile.rect.width, tile.rect.height, scale);
        let (mut size, mut format) = ((width as usize, height as usize), PixelFormat::PreMulArgb32);
        if shipping.held.get(&position) != Some(&hash) {
            let texture = if shipping.known.contains(&hash) {
                None
            } else {
                let mut own = TextureStore::new();
                let id = self.inner.as_ref()?.rasterize(tile, scale, &mut own, media_store)?;
                let texture = own.get(id)?;
                (size, format) = ((texture.width, texture.height), texture.format);
                Some(texture)
            };
            shipping.held.insert(position, hash);
            shipping.outbox.insert(position, Outgoing { hash, texture });
        }
        Some(texture_store.add(size.0, size.1, bytes::Bytes::new(), format))
    }

    fn font_system(&self) -> Option<Arc<Mutex<dyn FontSystem>>> {
        Some(Arc::clone(&self.fonts))
    }
}

/// Flatten the layer list into hit-test geometry for the broker.
/// Everything the broker needs to answer hit tests and hovers without a DOM
/// of its own, resolved here per box.
pub(crate) fn describe_hit<C: RenderConfiguration>(
    doc: &EngineDocument<C>,
    node: NodeId,
    base_url: Option<&Url>,
) -> (
    Option<String>,
    Option<String>,
    crate::fork_server::protocol::HitCursor,
    bool,
    Option<crate::fork_server::protocol::WireReferrerPolicy>,
) {
    use crate::fork_server::protocol::{HitCursor, MAX_HIT_TEXT};
    use gosub_interface::node::NodeType;
    // A URL past the bound is dropped, not cut: the broker navigates to it.
    let resolve = |raw: &str| {
        base_url
            .and_then(|b| b.join(raw).ok())
            .map(|u| u.to_string())
            .filter(|u| u.len() <= MAX_HIT_TEXT)
    };
    let mut link = None;
    let mut link_policy = None;
    let mut image = None;
    let mut editable = false;
    let mut cursor = if doc.node_type(node) == NodeType::TextNode {
        HitCursor::Text
    } else {
        HitCursor::Default
    };
    let mut id = Some(node);
    while let Some(current) = id {
        if link.is_none() && doc.tag_name(current) == Some("a") {
            if let Some(href) = doc.attribute(current, "href") {
                link = resolve(href);
                link_policy = crate::html::link_referrer_policy::<C>(doc, current).map(Into::into);
                cursor = HitCursor::Pointer;
            }
        }
        if image.is_none() && doc.tag_name(current) == Some("img") {
            image = gosub_render_pipeline::common::media::image_source::select_in_document::<C>(doc, current)
                .and_then(|selected| resolve(&selected.url));
        }
        if crate::html::is_text_input::<C>(doc, current) {
            editable = true;
            if cursor != HitCursor::Pointer {
                cursor = HitCursor::Text;
            }
        }
        id = doc.parent(current);
    }
    (link, image, cursor, editable, link_policy)
}

pub(crate) fn collect_hit_regions<C: RenderConfiguration>(
    layer_list: &LayerList,
    doc: &EngineDocument<C>,
    base_url: Option<&Url>,
) -> Vec<HitRegion> {
    use crate::fork_server::protocol::MAX_HIT_TEXT_TOTAL;
    let mut regions = Vec::new();
    let layer_ids = layer_list.layer_ids.read();
    let layers = layer_list.layers.read();
    let mut text_bytes = 0usize;
    let mut text_dropped = false;

    'outer: for layer_id in layer_ids.iter().rev() {
        let Some(layer) = layers.get(layer_id) else {
            continue;
        };
        for element_id in layer.elements.iter().rev() {
            let Some(element) = layer_list.layout_tree.get_node_by_id(*element_id) else {
                continue;
            };
            // A hidden box is not a hit target, the rule `LayerList::find_element_at` keeps
            // in-process.
            let style = layer_list
                .layout_tree
                .render_tree
                .doc
                .computed_style(element.dom_node_id);
            if !style.inherited.visibility.is_visible() {
                continue;
            }
            if regions.len() >= MAX_HIT_REGIONS {
                log::warn!(
                    "page has more than {MAX_HIT_REGIONS} hit-testable boxes;                      hit testing covers the topmost {MAX_HIT_REGIONS}"
                );
                break 'outer;
            }
            // A rotated or skewed box hit-tests as its bounding box here.
            let margin = layer_list.to_page(*element_id, element.box_model.margin_box);
            let (mut link, mut image, cursor, editable, link_referrer_policy) =
                describe_hit::<C>(doc, element.dom_node_id, base_url);
            // Past the page's text budget the region still hit-tests and
            // still says pointer; only the strings stay behind.
            text_bytes += link.as_ref().map_or(0, String::len) + image.as_ref().map_or(0, String::len);
            if text_bytes > MAX_HIT_TEXT_TOTAL {
                link = None;
                image = None;
                if !text_dropped {
                    text_dropped = true;
                    log::warn!("page carries more than {MAX_HIT_TEXT_TOTAL} bytes of link text; the rest ship without");
                }
            }
            regions.push(HitRegion {
                x: margin.x,
                y: margin.y,
                width: margin.width,
                height: margin.height,
                node_id: element.dom_node_id.into(),
                anchor: layer.anchor.into(),
                link,
                image,
                cursor,
                editable,
                link_referrer_policy,
            });
        }
    }
    regions
}
