//! Turns a frame's [`Scene`] into the JSON snapshot `script/motion` reads.
//!
//! Positions are in logical pixels from the window's top left. Items come in
//! painting order: each is a rectangle, shadow, path, underline, text run,
//! icon or image, clipped to the rectangle in its `clip`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use anyhow::Context as _;
use gpui::{
    AtlasKey, Background, Bounds, Corners, Edges, Hsla, PaintedPath, PathCurve, PathTile, Pixels,
    Point, PrimitiveBatch, Rgba, ScaledPixels, Scene, Size, decode_layer_tile,
};
use serde_json::{Value, json};

use super::{Recorder, glyph_key, tile_key};

/// The horizontal positions a glyph can be rasterized at within a pixel; see
/// gpui's `SUBPIXEL_VARIANTS_X`.
const SUBPIXEL_VARIANTS_X: f32 = 4.;

pub(super) fn write(
    recorder: &Recorder,
    scene: &Scene,
    path: &Path,
    viewport: Size<Pixels>,
    scale: f32,
) -> anyhow::Result<()> {
    let mut dump = Dump {
        recorder,
        scale,
        fonts: BTreeMap::new(),
        icons: BTreeSet::new(),
    };
    let mut items = Vec::new();
    dump.scene(scene, Point::default(), None, &mut items);
    items.sort_by_key(|item| (item.order, item.rank));
    let items = merge_text(items.into_iter().map(|item| item.value).collect());

    let snapshot = json!({
        "version": 1,
        "width": f32::from(viewport.width),
        "height": f32::from(viewport.height),
        "scale": scale,
        "fonts": dump.fonts,
        // Text in these families came out in a fallback font.
        "missing_fonts": recorder.missing_families,
        // The asset paths of the icons drawn, which the renderer reads from
        // the app's sources.
        "icons": dump.icons,
        // The top left of the first macOS traffic light, if the window has
        // them; the system draws them, so they are not among the items.
        "traffic_lights": recorder
            .traffic_lights
            .map(|position| [f32::from(position.x), f32::from(position.y)]),
        "items": items,
    });
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, serde_json::to_vec(&snapshot)?)
        .with_context(|| format!("writing {}", path.display()))
}

/// A tile a scroll layer is composited with: its draw order, its content
/// mask and the offset from the layer's content to the window.
type LayerTile = (u32, Bounds<ScaledPixels>, Point<ScaledPixels>);

struct Dump<'a> {
    recorder: &'a Recorder,
    scale: f32,
    fonts: BTreeMap<String, Value>,
    icons: BTreeSet<String>,
}

/// An item and where it sorts: by draw order, then by primitive kind as gpui
/// batches them, then by the order it was painted in.
struct Item {
    order: (u32, u32),
    rank: u8,
    value: Value,
}

impl Dump<'_> {
    /// Adds the primitives of `scene`, moved by `offset` (in scaled pixels)
    /// and clipped to `clip` as well as their own masks.
    fn scene(
        &mut self,
        scene: &Scene,
        offset: Point<ScaledPixels>,
        clip: Option<Bounds<ScaledPixels>>,
        items: &mut Vec<Item>,
    ) {
        let mut push = |order: (u32, u32), rank: u8, value: Option<Value>| {
            if let Some(value) = value {
                items.push(Item { order, rank, value });
            }
        };
        for shadow in &scene.shadows {
            // gpui keeps the shadow's own shape apart: `bounds` is only where
            // a drop shadow's blur can reach, and for an inset shadow it is
            // the element the shape is a hole in.
            let mut value = json!({
                "t": "shadow",
                "b": self.bounds(shadow.shape_bounds, offset),
                "r": self.corners(shadow.shape_corner_radii),
                "blur": self.px(shadow.blur_radius),
                "color": color(shadow.color),
                "inset": shadow.inset.as_bool(),
            });
            if shadow.inset.as_bool() {
                value["eb"] = self.bounds(shadow.bounds, offset);
                value["er"] = self.corners(shadow.corner_radii);
            }
            let value = self.with_clip(value, shadow.content_mask.bounds, offset, clip);
            push((shadow.order, 0), 0, Some(value));
        }
        for quad in &scene.quads {
            let fill = background(&quad.background);
            let border = quad.border_color.a > 0. && !edges_zero(&quad.border_widths);
            if fill.is_none() && !border {
                continue;
            }
            let mut value = json!({
                "t": "rect",
                "b": self.bounds(quad.bounds, offset),
                "r": self.corners(quad.corner_radii),
                "fill": fill,
            });
            if border {
                value["border"] = json!({
                    "color": color(quad.border_color),
                    "w": self.edges(quad.border_widths),
                    "style": format!("{:?}", quad.border_style).to_lowercase(),
                });
            }
            let value = self.with_clip(value, quad.content_mask.bounds, offset, clip);
            push((quad.order, 0), 1, Some(value));
        }
        for (path, order) in scene.paths.iter().zip(path_orders(scene)) {
            for value in self.path(path, offset, clip) {
                push(order, PATH_RANK, Some(value));
            }
        }
        for underline in &scene.underlines {
            let value = self.with_clip(
                json!({
                    "t": "underline",
                    "b": self.bounds(underline.bounds, offset),
                    "color": color(underline.color),
                    "thickness": self.px(underline.thickness),
                    "wavy": underline.wavy.as_bool(),
                }),
                underline.content_mask.bounds,
                offset,
                clip,
            );
            push((underline.order, 0), 3, Some(value));
        }
        for sprite in &scene.monochrome_sprites {
            let value = self.mono_sprite(
                sprite.bounds,
                sprite.color,
                &sprite.tile,
                sprite.content_mask.bounds,
                offset,
                clip,
            );
            push((sprite.order, 0), 4, value);
        }
        for sprite in &scene.subpixel_sprites {
            let value = self.mono_sprite(
                sprite.bounds,
                sprite.color,
                &sprite.tile,
                sprite.content_mask.bounds,
                offset,
                clip,
            );
            push((sprite.order, 0), 5, value);
        }

        // Scroll layers are composited as tiles: polychrome sprites whose
        // texture no atlas allocates. Their content is drawn in place of the
        // tiles, moved to where the tiles are.
        let mut layer_tiles: BTreeMap<u32, Vec<LayerTile>> = BTreeMap::new();
        for sprite in &scene.polychrome_sprites {
            if let Some((layer, tile)) =
                decode_layer_tile(sprite.tile.texture_id, sprite.tile.tile_id)
            {
                if let Some(frame) = scene.layers.frames.iter().find(|frame| frame.key == layer) {
                    let tile_origin = frame.tile_bounds(tile).origin;
                    let origin = sprite.bounds.origin + offset;
                    layer_tiles.entry(layer.0).or_default().push((
                        sprite.order,
                        sprite.content_mask.bounds,
                        Point::new(origin.x - tile_origin.x, origin.y - tile_origin.y),
                    ));
                }
                continue;
            }
            if let Some(group) = clip_group(scene, sprite) {
                let bounds = Bounds {
                    origin: sprite.bounds.origin + offset,
                    size: sprite.bounds.size,
                };
                let viewport = match clip {
                    Some(clip) => bounds.intersect(&clip),
                    None => bounds,
                };
                let shape = self.rounded_clip(bounds, sprite.corner_radii, group);
                let mut content = Vec::new();
                self.scene(group, offset, Some(viewport), &mut content);
                content.sort_by_key(|item| (item.order, item.rank));
                for (ix, mut item) in content.into_iter().enumerate() {
                    match item.value.get_mut("rclip").and_then(Value::as_array_mut) {
                        Some(shapes) => shapes.insert(0, shape.clone()),
                        None => item.value["rclip"] = json!([shape.clone()]),
                    }
                    push((sprite.order, ix as u32), 6, Some(item.value));
                }
                continue;
            }
            let value = self.poly_sprite(sprite, offset, clip);
            push((sprite.order, 0), 6, value);
        }
        for frame in &scene.layers.frames {
            let Some(tiles) = layer_tiles.get(&frame.key.0) else {
                continue;
            };
            let order = tiles.iter().map(|(order, ..)| *order).min().unwrap_or(0);
            let offset = tiles[0].2;
            let viewport = tiles
                .iter()
                .map(|(_, mask, _)| *mask)
                .reduce(|a, b| a.union(&b))
                .map(|mask| match clip {
                    Some(clip) => mask.intersect(&clip),
                    None => mask,
                });
            let mut content = Vec::new();
            match frame.content.scene() {
                Some(scene) => self.scene(scene, offset, viewport, &mut content),
                None => {
                    // Content in several parts only comes out per tile. A
                    // primitive over more than one tile comes out of each.
                    let mut seen = HashSet::new();
                    let coords = tiles_of(frame, tiles);
                    for (coord, tile_offset) in coords {
                        let mut tile_items = Vec::new();
                        self.scene(
                            &frame.tile_scene(coord),
                            tile_offset,
                            viewport,
                            &mut tile_items,
                        );
                        for item in tile_items {
                            if seen.insert(item.value.to_string()) {
                                content.push(item);
                            }
                        }
                    }
                }
            }
            content.sort_by_key(|item| (item.order, item.rank));
            for (ix, mut item) in content.into_iter().enumerate() {
                item.order = (order, ix as u32);
                item.rank = 6;
                items.push(item);
            }
        }
    }

    fn mono_sprite(
        &mut self,
        bounds: Bounds<ScaledPixels>,
        sprite_color: Hsla,
        tile: &gpui::AtlasTile,
        mask: Bounds<ScaledPixels>,
        offset: Point<ScaledPixels>,
        clip: Option<Bounds<ScaledPixels>>,
    ) -> Option<Value> {
        let value = match self.recorder.tiles.get(&tile_key(tile))? {
            AtlasKey::Glyph(params) => {
                let raster = self.recorder.raster_bounds.get(&glyph_key(params))?;
                let text = self
                    .recorder
                    .glyph_text
                    .get(&(params.font_id, params.glyph_id))
                    .cloned()
                    .unwrap_or_default();
                let font = self.font(params.font_id);
                let origin = bounds.origin + offset;
                let x = origin.x.0 - raster.origin.x.0 as f32
                    + params.subpixel_variant.x as f32 / SUBPIXEL_VARIANTS_X;
                let y = origin.y.0 - raster.origin.y.0 as f32;
                let size = f32::from(params.font_size);
                let advance = self
                    .recorder
                    .advances
                    .get(&(params.font_id, params.glyph_id))
                    .map(|advance| round(advance * size));
                let lead = self
                    .recorder
                    .leads
                    .get(&(params.font_id, params.glyph_id))
                    .map(|lead| round(lead * size));
                json!({
                    "t": "glyph",
                    "font": font,
                    "size": size,
                    "color": color(sprite_color),
                    "x": round(x / self.scale),
                    "y": round(y / self.scale),
                    "adv": advance,
                    "lead": lead,
                    "sp": self.space_advance(params.font_id).map(|advance| round(advance * size)),
                    "s": text,
                })
            }
            AtlasKey::Svg(params) => {
                let path = params.path.to_string();
                self.icons.insert(path.clone());
                json!({
                    "t": "icon",
                    "path": path,
                    "b": self.bounds(bounds, offset),
                    "color": color(sprite_color),
                })
            }
            AtlasKey::Image(_) => return None,
        };
        Some(self.with_clip(value, mask, offset, clip))
    }

    fn poly_sprite(
        &mut self,
        sprite: &gpui::PolychromeSprite,
        offset: Point<ScaledPixels>,
        clip: Option<Bounds<ScaledPixels>>,
    ) -> Option<Value> {
        let kind = match self.recorder.tiles.get(&tile_key(&sprite.tile)) {
            Some(AtlasKey::Glyph(params)) => {
                let text = self
                    .recorder
                    .glyph_text
                    .get(&(params.font_id, params.glyph_id))
                    .cloned()
                    .unwrap_or_default();
                json!({ "emoji": text })
            }
            Some(AtlasKey::Image(params)) => json!({ "image": params.image_id.0 }),
            _ => json!({}),
        };
        let mut value = json!({
            "t": "image",
            "b": self.bounds(sprite.bounds, offset),
            "r": self.corners(sprite.corner_radii),
            "opacity": sprite.opacity,
        });
        if let (Value::Object(value), Value::Object(kind)) = (&mut value, kind) {
            value.extend(kind);
        }
        Some(self.with_clip(value, sprite.content_mask.bounds, offset, clip))
    }

    fn font(&mut self, id: gpui::FontId) -> String {
        let key = id.0.to_string();
        if !self.fonts.contains_key(&key) {
            // A font no family asked for is one the text system fell back
            // to for a character the asked for font lacks.
            let fonts = self
                .recorder
                .fonts
                .get(&id)
                .map(Vec::as_slice)
                .unwrap_or_default();
            // Fonts asked for with different features resolve alike.
            let mut families = Vec::<String>::new();
            for font in fonts {
                if !families
                    .iter()
                    .any(|family| *family == font.family.as_ref())
                {
                    families.push(font.family.to_string());
                }
            }
            let value = json!({
                "families": families,
                "weight": fonts.first().map(|font| font.weight.0),
                "style": fonts.first().map(|font| format!("{:?}", font.style).to_lowercase()),
            });
            self.fonts.insert(key.clone(), value);
        }
        key
    }

    /// The advance of a space in `font`, as a fraction of the font size, if
    /// a line with a space in it was shaped in that font.
    fn space_advance(&self, font: gpui::FontId) -> Option<f32> {
        self.recorder
            .glyph_text
            .iter()
            .find(|((font_id, _), text)| *font_id == font && text.as_str() == " ")
            .and_then(|(key, _)| self.recorder.advances.get(key))
            .copied()
    }

    /// `path` as path items. gpui keeps only the tiles a path's curves were
    /// binned into, each listing every curve that passes near it, so the
    /// outline is put back together from those lists. Tiles wholly outside
    /// the path's mask are dropped while painting, and with them any curve
    /// only they listed. Such a path comes out tile by tile instead, each
    /// tile filled as the shader fills it.
    fn path(
        &self,
        path: &PaintedPath,
        offset: Point<ScaledPixels>,
        clip: Option<Bounds<ScaledPixels>>,
    ) -> Vec<Value> {
        let mut paints = Vec::new();
        let mut curves = Vec::new();
        let mut tiles = Vec::new();
        path.append_to(&mut paints, &mut curves, &mut tiles);
        let Some(paint) = paints.first() else {
            return Vec::new();
        };
        let Some(fill) = background(&paint.color) else {
            return Vec::new();
        };
        let even_odd = paint.even_odd.as_bool();
        let point = |p: Point<f32>| {
            (
                round((p.x + offset.x.0) / self.scale),
                round((p.y + offset.y.0) / self.scale),
            )
        };
        let item = |d: String, mask: Bounds<ScaledPixels>| {
            let mut value = json!({
                "t": "path",
                "d": d,
                "fill": fill,
                "gb": self.bounds(paint.bounds, offset),
            });
            if even_odd {
                value["rule"] = json!("evenodd");
            }
            self.with_clip(value, mask, offset, clip)
        };
        let mask = paint.content_mask.bounds;
        if let Some(contours) = closed_contours(&curves, &tiles) {
            let mut d = String::new();
            for contour in contours {
                for (ix, curve) in contour.iter().enumerate() {
                    if ix == 0 {
                        let (x, y) = point(curve.start);
                        d.push_str(&format!("M{x} {y}"));
                    }
                    let (cx, cy) = point(curve.control);
                    let (x, y) = point(curve.end);
                    d.push_str(&format!("Q{cx} {cy} {x} {y}"));
                }
                d.push('Z');
            }
            return vec![item(d, mask)];
        }

        let mut values = Vec::new();
        let mut solid = String::new();
        for tile in &tiles {
            let bounds = tile_bounds(tile);
            if bounds.intersect(&mask).is_empty() {
                continue;
            }
            let start = tile.curve_start as usize;
            let listed = curves
                .get(start..start + tile.curve_count as usize)
                .unwrap_or_default();
            if listed.is_empty() {
                if fills(tile.backdrop, even_odd) {
                    solid.push_str(&rect_path(
                        point(tile.top_left),
                        point(tile.bottom_right),
                        1,
                    ));
                }
                continue;
            }
            values.push(item(
                tile_fill(tile, listed, even_odd, &point),
                bounds.intersect(&mask),
            ));
        }
        if !solid.is_empty() {
            values.push(item(solid, mask));
        }
        values
    }

    /// A rounded clip group's shape: its bounds, then each corner's
    /// horizontal and vertical radius from the top left clockwise.
    fn rounded_clip(
        &self,
        bounds: Bounds<ScaledPixels>,
        horizontal: Corners<ScaledPixels>,
        group: &Scene,
    ) -> Value {
        // The group's scene carries the vertical radii as the colour of a
        // frame that is never composited.
        let vertical = group
            .layers
            .frames
            .iter()
            .find(|frame| frame.key == CLIP_GEOMETRY_KEY)
            .map(|frame| {
                let Rgba { r, g, b, a } = frame.background;
                [r, g, b, a]
            })
            .unwrap_or([
                horizontal.top_left.0,
                horizontal.top_right.0,
                horizontal.bottom_right.0,
                horizontal.bottom_left.0,
            ]);
        let horizontal = [
            horizontal.top_left.0,
            horizontal.top_right.0,
            horizontal.bottom_right.0,
            horizontal.bottom_left.0,
        ];
        let mut shape = vec![
            self.px(bounds.origin.x),
            self.px(bounds.origin.y),
            self.px(bounds.size.width),
            self.px(bounds.size.height),
        ];
        for (x, y) in horizontal.into_iter().zip(vertical) {
            shape.push(round(x / self.scale));
            shape.push(round(y / self.scale));
        }
        json!(shape)
    }

    fn with_clip(
        &self,
        mut value: Value,
        mask: Bounds<ScaledPixels>,
        offset: Point<ScaledPixels>,
        clip: Option<Bounds<ScaledPixels>>,
    ) -> Value {
        let mask = Bounds {
            origin: mask.origin + offset,
            size: mask.size,
        };
        let mask = match clip {
            Some(clip) => mask.intersect(&clip),
            None => mask,
        };
        value["clip"] = self.bounds(mask, Point::default());
        value
    }

    fn px(&self, value: ScaledPixels) -> f32 {
        round(value.0 / self.scale)
    }

    fn bounds(&self, bounds: Bounds<ScaledPixels>, offset: Point<ScaledPixels>) -> Value {
        let origin = bounds.origin + offset;
        json!([
            self.px(origin.x),
            self.px(origin.y),
            self.px(bounds.size.width),
            self.px(bounds.size.height),
        ])
    }

    fn corners(&self, corners: Corners<ScaledPixels>) -> Value {
        json!([
            self.px(corners.top_left),
            self.px(corners.top_right),
            self.px(corners.bottom_right),
            self.px(corners.bottom_left),
        ])
    }

    fn edges(&self, edges: Edges<ScaledPixels>) -> Value {
        json!([
            self.px(edges.top),
            self.px(edges.right),
            self.px(edges.bottom),
            self.px(edges.left),
        ])
    }
}

/// The tiles a layer composites, each with the offset from its tile space to
/// the window.
fn tiles_of(
    frame: &gpui::LayerFrame,
    tiles: &[LayerTile],
) -> Vec<(gpui::TileCoord, Point<ScaledPixels>)> {
    let side = frame.tile_size as f32;
    let offset = tiles[0].2;
    // Every tile of the layer shares one offset to the window; the tiles in
    // view are those whose content-space bounds fall in the viewport.
    let viewport = tiles
        .iter()
        .map(|(_, mask, _)| *mask)
        .reduce(|a, b| a.union(&b))
        .unwrap_or_default();
    let left = ((viewport.origin.x.0 - offset.x.0) / side).floor() as i32;
    let top = ((viewport.origin.y.0 - offset.y.0) / side).floor() as i32;
    let right = ((viewport.origin.x.0 + viewport.size.width.0 - offset.x.0) / side).ceil() as i32;
    let bottom = ((viewport.origin.y.0 + viewport.size.height.0 - offset.y.0) / side).ceil() as i32;
    let mut coords = Vec::new();
    for y in top..bottom {
        for x in left..right {
            let coord = gpui::TileCoord { x, y };
            let tile_origin = frame.tile_bounds(coord).origin;
            coords.push((coord, offset + tile_origin));
        }
    }
    coords
}

/// Joins glyphs into runs of text: the glyphs of one line in one font and
/// clip, with the spaces between them put back, which paint nothing and so
/// are not in the scene. Colours change within a run, as syntax highlighting
/// does: `colors` holds `[start, length, color]` spans of its characters.
/// gpui sorts sprites by draw order, which scatters the glyphs of a line, so
/// they are joined by position. A run takes the place of its last painted
/// glyph.
fn merge_text(items: Vec<Value>) -> Vec<Value> {
    let mut lines: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (ix, item) in items.iter().enumerate() {
        if item["t"] == "glyph" {
            let key = json!([item["font"], item["size"], item["y"], item["clip"]]);
            lines.entry(key.to_string()).or_default().push(ix);
        }
    }
    let mut runs_at: BTreeMap<usize, Vec<Value>> = BTreeMap::new();
    for mut glyphs in lines.into_values() {
        glyphs.sort_by(|a, b| {
            let x = |ix: &usize| items[*ix]["x"].as_f64().unwrap_or_default();
            x(a).total_cmp(&x(b))
        });
        let size = items[glyphs[0]]["size"].as_f64().unwrap_or(12.);
        let space = space_advance(&items, &glyphs)
            .unwrap_or(size * 0.28)
            .max(0.5);
        let mut run = Run::default();
        let mut previous_x = f64::NEG_INFINITY;
        let mut end = f64::NEG_INFINITY;
        for ix in glyphs {
            let glyph = &items[ix];
            // A ligature over spacers starts where its first spacer does.
            let lead = glyph["lead"].as_f64().unwrap_or_default();
            let x = glyph["x"].as_f64().unwrap_or_default() - lead;
            let text = glyph["s"].as_str().unwrap_or_default();
            let color = glyph["color"].as_str().unwrap_or_default();
            let advance = glyph["adv"].as_f64().unwrap_or(size * 0.6) + lead;
            if !run.chars.is_empty() {
                if (x - previous_x).abs() < 0.01 {
                    // The same glyph twice, from two tiles of a scroll layer.
                    continue;
                }
                let gap = x - end;
                let spaces = (gap / space).round();
                if gap > space * 0.5 && (spaces > 8. || (gap - spaces * space).abs() > space * 0.4)
                {
                    run.flush(&items, &mut runs_at);
                } else {
                    for n in 0..spaces.max(0.) as usize {
                        run.push(end + n as f64 * space, " ", None);
                    }
                }
            }
            let count = text.chars().count().max(1);
            // Each character of a ligature gets an even share of its advance.
            for (n, ch) in text.chars().enumerate() {
                let mut buf = [0; 4];
                run.push(
                    x + advance * n as f64 / count as f64,
                    ch.encode_utf8(&mut buf),
                    Some(color),
                );
            }
            run.last = run.last.max(ix);
            run.first.get_or_insert(ix);
            previous_x = x;
            end = x + advance;
        }
        run.flush(&items, &mut runs_at);
    }
    let mut merged = Vec::with_capacity(items.len());
    for (ix, item) in items.into_iter().enumerate() {
        if item["t"] != "glyph" {
            merged.push(item);
        }
        if let Some(runs) = runs_at.remove(&ix) {
            merged.extend(runs);
        }
    }
    merged
}

#[derive(Default)]
struct Run {
    chars: Vec<(f64, String)>,
    /// `[start, length, color]` spans over `chars`.
    colors: Vec<(usize, usize, String)>,
    first: Option<usize>,
    last: usize,
}

impl Run {
    /// Adds a character at `x`. A space takes the colour of what it follows.
    fn push(&mut self, x: f64, ch: &str, color: Option<&str>) {
        let ix = self.chars.len();
        self.chars.push((round64(x), ch.to_string()));
        match (self.colors.last_mut(), color) {
            (Some(span), None) => span.1 += 1,
            (Some(span), Some(color)) if span.2 == color => span.1 += 1,
            (_, Some(color)) => self.colors.push((ix, 1, color.to_string())),
            (None, None) => {}
        }
    }

    fn flush(&mut self, items: &[Value], runs_at: &mut BTreeMap<usize, Vec<Value>>) {
        let Some(first) = self.first.take() else {
            return;
        };
        let first = &items[first];
        runs_at.entry(self.last).or_default().push(json!({
            "t": "text",
            "font": first["font"],
            "size": first["size"],
            "y": first["y"],
            "text": self.chars.iter().map(|(_, ch)| ch.as_str()).collect::<String>(),
            "x": self.chars.iter().map(|(x, _)| *x).collect::<Vec<_>>(),
            "colors": self.colors.iter().map(|(start, len, color)| json!([start, len, color])).collect::<Vec<_>>(),
            "clip": first["clip"],
        }));
        *self = Run::default();
    }
}

/// The advance of a space in the font of `glyphs`, if one was shaped.
fn space_advance(items: &[Value], glyphs: &[usize]) -> Option<f64> {
    if let Some(space) = items[glyphs[0]]["sp"].as_f64() {
        return Some(space);
    }
    // Monospaced text has every advance the same; otherwise a space is
    // about a quarter of an em.
    let mut advances = glyphs.iter().filter_map(|ix| items[*ix]["adv"].as_f64());
    let first = advances.next()?;
    let monospaced = advances.all(|advance| (advance - first).abs() < 0.01);
    monospaced.then_some(first)
}

fn round64(value: f64) -> f64 {
    (value * 100.).round() / 100.
}

fn edges_zero(edges: &Edges<ScaledPixels>) -> bool {
    edges.top.0 == 0. && edges.right.0 == 0. && edges.bottom.0 == 0. && edges.left.0 == 0.
}

fn round(value: f32) -> f32 {
    (value * 100.).round() / 100.
}

fn color(color: Hsla) -> String {
    let Rgba { r, g, b, a } = Rgba::from(color);
    format!(
        "rgba({},{},{},{})",
        (r * 255.).round(),
        (g * 255.).round(),
        (b * 255.).round(),
        round(a)
    )
}

/// A fill as `{ "type": "solid" | "linear" | "pattern", ... }`, or `None`
/// when it paints nothing. gpui keeps a background's parts private, so they
/// are read from its serialized form.
fn background(background: &Background) -> Option<Value> {
    let value = serde_json::to_value(background).ok()?;
    let hsla = |value: &Value| serde_json::from_value::<Hsla>(value.clone()).ok();
    match value["tag"].as_str()? {
        "Solid" => {
            let solid = hsla(&value["solid"])?;
            (solid.a > 0.).then(|| json!({ "type": "solid", "color": color(solid) }))
        }
        "LinearGradient" => {
            let stops = value["colors"]
                .as_array()?
                .iter()
                .filter_map(|stop| {
                    Some(json!([
                        color(hsla(&stop["color"])?),
                        stop["percentage"].as_f64()?
                    ]))
                })
                .collect::<Vec<_>>();
            Some(json!({
                "type": "linear",
                "angle": value["gradient_angle_or_pattern_height"],
                "stops": stops,
            }))
        }
        _ => {
            let solid = hsla(&value["solid"])?;
            Some(json!({ "type": "pattern", "color": color(solid) }))
        }
    }
}

/// gpui sorts primitives of one draw order by kind, paths after shadows and
/// quads.
const PATH_RANK: u8 = 2;

/// Where each of `scene`'s paths sorts among the other items. gpui keeps a
/// path's draw order to itself, but hands the primitives out in drawing
/// order, so a path sorts right after the last primitive drawn before it.
fn path_orders(scene: &Scene) -> Vec<(u32, u32)> {
    let mut orders = Vec::with_capacity(scene.paths.len());
    let mut before: Option<(u32, u8)> = None;
    let last = |order: Option<u32>, rank: u8| order.map(|order| (order, rank));
    for batch in scene.batches() {
        let drawn = match batch {
            PrimitiveBatch::Paths(range) => {
                // A primitive of the same order sorts before a path only
                // when its kind does, so after one of a later kind the
                // path's order is greater.
                let order = match before {
                    Some((order, rank)) if rank < PATH_RANK => (order, 0),
                    Some((order, _)) => (order, 1),
                    None => (0, 0),
                };
                orders.extend(range.map(|_| order));
                continue;
            }
            PrimitiveBatch::Shadows(range) => {
                last(scene.shadows.get(range.end - 1).map(|item| item.order), 0)
            }
            PrimitiveBatch::Quads(range) => {
                last(scene.quads.get(range.end - 1).map(|item| item.order), 1)
            }
            PrimitiveBatch::Underlines(range) => last(
                scene.underlines.get(range.end - 1).map(|item| item.order),
                3,
            ),
            PrimitiveBatch::MonochromeSprites { range, .. } => last(
                scene
                    .monochrome_sprites
                    .get(range.end - 1)
                    .map(|item| item.order),
                4,
            ),
            PrimitiveBatch::SubpixelSprites { range, .. } => last(
                scene
                    .subpixel_sprites
                    .get(range.end - 1)
                    .map(|item| item.order),
                5,
            ),
            PrimitiveBatch::PolychromeSprites { range, .. } => last(
                scene
                    .polychrome_sprites
                    .get(range.end - 1)
                    .map(|item| item.order),
                6,
            ),
            // Not exported, so nothing sorts against them.
            PrimitiveBatch::Surfaces(_) | PrimitiveBatch::NativeViews(_) => None,
        };
        if drawn.is_some() {
            before = drawn;
        }
    }
    // Every path is in a batch, but a scene cut short must not lose any.
    orders.resize(
        scene.paths.len(),
        before.map_or((0, 0), |(order, _)| (order, 1)),
    );
    orders
}

/// A quadratic curve of a path in the direction the path runs.
struct DirectedCurve {
    start: Point<f32>,
    control: Point<f32>,
    end: Point<f32>,
}

/// gpui stores each curve running downward, as `a t² + b t + p0`, with
/// `sign` telling whether the path runs that way.
fn directed(curve: &PathCurve) -> DirectedCurve {
    let control = Point::new(curve.p0.x + curve.b.x / 2., curve.p0.y + curve.b.y / 2.);
    if curve.sign >= 0. {
        DirectedCurve {
            start: curve.p0,
            control,
            end: curve.p1,
        }
    } else {
        DirectedCurve {
            start: curve.p1,
            control,
            end: curve.p0,
        }
    }
}

type CurveKey = [u32; 9];

fn curve_key(curve: &PathCurve) -> CurveKey {
    [
        curve.p0.x.to_bits(),
        curve.p0.y.to_bits(),
        curve.p1.x.to_bits(),
        curve.p1.y.to_bits(),
        curve.a.x.to_bits(),
        curve.a.y.to_bits(),
        curve.b.x.to_bits(),
        curve.b.y.to_bits(),
        curve.sign.to_bits(),
    ]
}

fn point_key(point: Point<f32>) -> (u32, u32) {
    (point.x.to_bits(), point.y.to_bits())
}

/// The path's closed contours, from the curves its tiles list, or none
/// when they do not close, because tiles listing some curves were dropped.
///
/// A curve is listed by every tile it passes near, so the tiles' lists hold
/// copies of it. A path can also hold the same curve more than once, which
/// then shows as that many copies in one tile's list.
fn closed_contours(curves: &[PathCurve], tiles: &[PathTile]) -> Option<Vec<Vec<DirectedCurve>>> {
    let mut copies: HashMap<CurveKey, (usize, usize)> = HashMap::new();
    let mut in_tile: HashMap<CurveKey, usize> = HashMap::new();
    for tile in tiles {
        in_tile.clear();
        let start = tile.curve_start as usize;
        let listed = curves.get(start..start + tile.curve_count as usize)?;
        for (ix, curve) in listed.iter().enumerate() {
            let key = curve_key(curve);
            let count = in_tile.entry(key).or_default();
            *count += 1;
            let entry = copies.entry(key).or_insert((start + ix, 0));
            entry.1 = entry.1.max(*count);
        }
    }
    let mut pieces: Vec<DirectedCurve> = Vec::new();
    let mut keys: Vec<(usize, CurveKey)> = copies
        .iter()
        .map(|(key, (first, _))| (*first, *key))
        .collect();
    // In the order the tiles list them, so a snapshot is the same each time.
    keys.sort_unstable();
    for (first, key) in keys {
        let count = copies.get(&key).map_or(0, |(_, count)| *count);
        let curve = curves.get(first)?;
        pieces.extend((0..count).map(|_| directed(curve)));
    }
    if pieces.is_empty() {
        return None;
    }

    let mut starting_at: HashMap<(u32, u32), Vec<usize>> = HashMap::new();
    for (ix, piece) in pieces.iter().enumerate().rev() {
        starting_at
            .entry(point_key(piece.start))
            .or_default()
            .push(ix);
    }
    let mut used = vec![false; pieces.len()];
    let mut contours = Vec::new();
    for first in 0..pieces.len() {
        if used[first] {
            continue;
        }
        let origin = point_key(pieces[first].start);
        let mut contour = Vec::new();
        let mut current = Some(first);
        while let Some(ix) = current {
            used[ix] = true;
            contour.push(ix);
            let end = point_key(pieces[ix].end);
            if end == origin {
                break;
            }
            current = starting_at.get_mut(&end).and_then(|starts| {
                while let Some(next) = starts.pop() {
                    if !used[next] {
                        return Some(next);
                    }
                }
                None
            });
            current?;
        }
        contours.push(contour);
    }

    let mut pieces: Vec<Option<DirectedCurve>> = pieces.into_iter().map(Some).collect();
    Some(
        contours
            .into_iter()
            .map(|contour| {
                contour
                    .into_iter()
                    .filter_map(|ix| pieces.get_mut(ix).and_then(Option::take))
                    .collect()
            })
            .collect(),
    )
}

fn tile_bounds(tile: &PathTile) -> Bounds<ScaledPixels> {
    Bounds::from_corners(
        Point::new(ScaledPixels(tile.top_left.x), ScaledPixels(tile.top_left.y)),
        Point::new(
            ScaledPixels(tile.bottom_right.x),
            ScaledPixels(tile.bottom_right.y),
        ),
    )
}

fn fills(winding: i32, even_odd: bool) -> bool {
    if even_odd {
        winding % 2 != 0
    } else {
        winding != 0
    }
}

/// A rectangle as path data, `times` times over, turning one way for a
/// positive count and the other for a negative one. Every region the tile
/// fills are made of turns the same way, so their windings add up.
fn rect_path(top_left: (f32, f32), bottom_right: (f32, f32), times: i32) -> String {
    let (left, top) = top_left;
    let (right, bottom) = bottom_right;
    let once = if times >= 0 {
        format!("M{left} {top}L{left} {bottom}L{right} {bottom}L{right} {top}Z")
    } else {
        format!("M{left} {top}L{right} {top}L{right} {bottom}L{left} {bottom}Z")
    };
    once.repeat(times.unsigned_abs() as usize)
}

/// What `tile` fills, as path data to be clipped to the tile.
///
/// The shader takes a pixel's winding along a leftward ray as the tile's
/// backdrop, plus the sign of every listed curve that crosses the pixel's
/// row to its left, less a correction for each listed end point left of the
/// tile's reference corner: its step, for a pixel at or below the end
/// point, minus its step for a reference at or below it. Each of those
/// terms is a region with a winding of one (right of a curve within its
/// rows, everything at or below a row), so the tile is that sum of regions,
/// and a fill rule over the sum fills what the shader fills.
fn tile_fill(
    tile: &PathTile,
    listed: &[PathCurve],
    even_odd: bool,
    point: &impl Fn(Point<f32>) -> (f32, f32),
) -> String {
    let mut left = tile.top_left.x;
    let mut right = tile.bottom_right.x;
    let mut bottom = tile.bottom_right.y;
    for curve in listed {
        left = left.min(curve.p0.x).min(curve.p1.x);
        right = right.max(curve.p0.x).max(curve.p1.x);
        bottom = bottom.max(curve.p1.y);
    }
    // Past every curve and the tile, so no region's own edge falls inside.
    let (left, right, bottom, top) = (left - 1., right + 1., bottom + 1., tile.top_left.y - 1.);

    let mut d = String::new();
    let mut constant = tile.backdrop;
    for curve in listed {
        let sign = if curve.sign >= 0. { 1 } else { -1 };
        let (x0, y0) = point(curve.p0);
        let (x1, y1) = point(curve.p1);
        let control = point(Point::new(
            curve.p0.x + curve.b.x / 2.,
            curve.p0.y + curve.b.y / 2.,
        ));
        let (edge, _) = point(Point::new(right, 0.));
        if y1 > y0 {
            d.push_str(&if sign > 0 {
                format!(
                    "M{x0} {y0}Q{} {} {x1} {y1}L{edge} {y1}L{edge} {y0}Z",
                    control.0, control.1
                )
            } else {
                format!(
                    "M{x0} {y0}L{edge} {y0}L{edge} {y1}L{x1} {y1}Q{} {} {x0} {y0}Z",
                    control.0, control.1
                )
            });
        }
        for (endpoint, step) in [(curve.p0, sign), (curve.p1, -sign)] {
            if endpoint.x <= tile.reference.x {
                if endpoint.y <= tile.reference.y {
                    constant += step;
                }
                d.push_str(&rect_path(
                    point(Point::new(left, endpoint.y)),
                    point(Point::new(right, bottom)),
                    -step,
                ));
            }
        }
    }
    let constant = if even_odd { constant % 2 } else { constant };
    d.push_str(&rect_path(
        point(Point::new(left, top)),
        point(Point::new(right, bottom)),
        constant,
    ));
    d
}

/// gpui-fast composites a rounded overflow clip as a polychrome sprite
/// whose texture index, from this base, names the frame holding the
/// clipped content's own scene.
const CLIP_TEXTURE_BASE: u32 = 0xF100_0000;
/// Where the keys of those frames start.
const CLIP_FRAME_BASE: u32 = 0x0100_0000;
/// The key of the frame in a clip group's scene that carries its shape.
const CLIP_GEOMETRY_KEY: gpui::LayerKey = gpui::LayerKey(u32::MAX);

/// The scene of the rounded clip group `sprite` composites, if it is one.
fn clip_group<'a>(scene: &'a Scene, sprite: &gpui::PolychromeSprite) -> Option<&'a Scene> {
    let texture = sprite.tile.texture_id;
    if texture.kind != gpui::AtlasTextureKind::Polychrome || texture.index < CLIP_TEXTURE_BASE {
        return None;
    }
    let key = gpui::LayerKey(CLIP_FRAME_BASE + (texture.index - CLIP_TEXTURE_BASE));
    scene
        .layers
        .frames
        .iter()
        .find(|frame| frame.key == key && frame.tile_size == 0)
        .and_then(|frame| frame.content.scene())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{ContentMask, PathBuilder, px};

    fn square(left: f32, top: f32, side: f32, mask: Bounds<Pixels>) -> PaintedPath {
        let mut builder = PathBuilder::fill();
        builder.move_to(Point::new(px(left), px(top)));
        builder.line_to(Point::new(px(left + side), px(top)));
        builder.line_to(Point::new(px(left + side), px(top + side)));
        builder.line_to(Point::new(px(left), px(top + side)));
        builder.close();
        let path = builder.build().expect("a square builds");
        PaintedPath::new(path, 1., ContentMask { bounds: mask }, gpui::black().into())
    }

    fn mask(left: f32, top: f32, width: f32, height: f32) -> Bounds<Pixels> {
        Bounds::new(
            Point::new(px(left), px(top)),
            gpui::size(px(width), px(height)),
        )
    }

    fn parts(path: &PaintedPath) -> (Vec<PathCurve>, Vec<PathTile>) {
        let mut paints = Vec::new();
        let mut curves = Vec::new();
        let mut tiles = Vec::new();
        path.append_to(&mut paints, &mut curves, &mut tiles);
        (curves, tiles)
    }

    /// The winding of path data made of straight edges at `point`, counting
    /// crossings of a rightward ray. A `Q` here always has its control on
    /// the line, so it counts as one.
    fn winding(d: &str, point: (f32, f32)) -> i32 {
        let mut numbers = Vec::new();
        let mut commands = Vec::new();
        let mut current = String::new();
        let flush = |current: &mut String, numbers: &mut Vec<f32>| {
            if !current.is_empty() {
                numbers.push(current.parse::<f32>().expect("a number"));
                current.clear();
            }
        };
        for ch in d.chars() {
            match ch {
                'M' | 'L' | 'Q' | 'Z' => {
                    flush(&mut current, &mut numbers);
                    commands.push((ch, numbers.len()));
                }
                ' ' => flush(&mut current, &mut numbers),
                _ => current.push(ch),
            }
        }
        flush(&mut current, &mut numbers);
        let mut edges = Vec::new();
        let (mut start, mut at) = ((0., 0.), (0., 0.));
        for (command, ix) in commands {
            let end = match command {
                'M' => {
                    start = (numbers[ix], numbers[ix + 1]);
                    at = start;
                    continue;
                }
                'L' => (numbers[ix], numbers[ix + 1]),
                'Q' => (numbers[ix + 2], numbers[ix + 3]),
                _ => start,
            };
            edges.push((at, end));
            at = end;
        }
        let mut total = 0;
        for ((x0, y0), (x1, y1)) in edges {
            let crosses_down = y0 <= point.1 && point.1 < y1;
            let crosses_up = y1 <= point.1 && point.1 < y0;
            if crosses_down || crosses_up {
                let x = x0 + (point.1 - y0) / (y1 - y0) * (x1 - x0);
                if x > point.0 {
                    total += if crosses_down { 1 } else { -1 };
                }
            }
        }
        total
    }

    #[test]
    fn a_whole_path_comes_back_as_its_closed_outline() {
        let path = square(10., 10., 40., mask(0., 0., 200., 200.));
        let (curves, tiles) = parts(&path);
        let contours = closed_contours(&curves, &tiles).expect("the outline closes");
        assert_eq!(contours.len(), 1);
        let mut corners: Vec<(f32, f32)> = contours[0]
            .iter()
            .map(|curve| (curve.start.x, curve.start.y))
            .collect();
        corners.sort_by(|a, b| a.partial_cmp(b).expect("no NaN"));
        corners.dedup();
        assert_eq!(
            corners,
            vec![(10., 10.), (10., 50.), (50., 10.), (50., 50.)]
        );
    }

    #[test]
    fn a_path_cut_by_its_mask_fills_each_tile_as_the_shader_does() {
        // Tiles past the mask are dropped, and the square's far edges with them.
        let path = square(10., 10., 400., mask(0., 0., 60., 60.));
        let (curves, tiles) = parts(&path);
        assert!(closed_contours(&curves, &tiles).is_none());

        let point = |p: Point<f32>| (p.x, p.y);
        let mut checked = 0;
        for tile in &tiles {
            let start = tile.curve_start as usize;
            let listed = &curves[start..start + tile.curve_count as usize];
            let bounds = tile_bounds(tile);
            for y in (bounds.top().0 as i32..bounds.bottom().0 as i32).step_by(3) {
                for x in (bounds.left().0 as i32..bounds.right().0 as i32).step_by(3) {
                    let center = (x as f32 + 0.5, y as f32 + 0.5);
                    if center.0 > 60. || center.1 > 60. {
                        continue;
                    }
                    let inside =
                        (10. ..410.).contains(&center.0) && (10. ..410.).contains(&center.1);
                    let filled = if listed.is_empty() {
                        fills(tile.backdrop, false)
                    } else {
                        winding(&tile_fill(tile, listed, false, &point), center) != 0
                    };
                    assert_eq!(filled, inside, "at {center:?}");
                    checked += 1;
                }
            }
        }
        assert!(checked > 100);
    }
}
