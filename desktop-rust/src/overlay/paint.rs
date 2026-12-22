//! Drawing helpers: text effects, glass surfaces, icons and fonts.

use std::fs;
use std::sync::Arc;

use eframe::egui::{
    self,
    emath::TSTransform,
    epaint::{Mesh, RectShape, TextShape, Vertex},
    Color32, FontData, FontDefinitions, FontFamily, FontId, Galley, Painter, Pos2, Rect, Rounding, Shape, Stroke,
    TextureHandle, TextureId, Vec2,
};

pub fn bold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("bold".into()))
}

pub fn regular(size: f32) -> FontId {
    FontId::new(size, FontFamily::Proportional)
}

pub fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

pub fn smoothstep(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

pub fn ease_in_out(t: f32) -> f32 {
    0.5 - 0.5 * (t.clamp(0.0, 1.0) * std::f32::consts::PI).cos()
}

pub fn ease_out(t: f32) -> f32 {
    1.0 - (1.0 - t.clamp(0.0, 1.0)).powi(4)
}

/// egui blends in gamma space, but `Color32::from_rgba_unmultiplied` premultiplies in linear space,
/// which turns a 7% white line into a glaring ~30% one. Premultiply in gamma space instead.
pub fn rgba(c: [u8; 3], a: f32) -> Color32 {
    let a = a.clamp(0.0, 1.0);
    let m = c.map(|v| (v as f32 * a).round() as u8);
    Color32::from_rgba_premultiplied(m[0], m[1], m[2], (a * 255.0).round() as u8)
}

pub fn mix(a: [u8; 3], b: [u8; 3], t: f32) -> [u8; 3] {
    std::array::from_fn(|i| lerp(a[i] as f32, b[i] as f32, t.clamp(0.0, 1.0)).round() as u8)
}

fn mix_col(a: Color32, b: Color32, t: f32) -> Color32 {
    let (a, b) = (a.to_array(), b.to_array());
    let m: [u8; 4] = std::array::from_fn(|i| lerp(a[i] as f32, b[i] as f32, t).round() as u8);
    Color32::from_rgba_premultiplied(m[0], m[1], m[2], m[3])
}

// --- Fonts ---

#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct Scripts {
    pub han: bool,
    pub kana: bool,
    pub hangul: bool,
}

impl Scripts {
    pub fn scan(&mut self, text: &str) {
        for c in text.chars() {
            match c as u32 {
                0x3040..=0x30FF => self.kana = true,
                0x1100..=0x11FF | 0x3130..=0x318F | 0xAC00..=0xD7AF => self.hangul = true,
                0x2E80..=0x303F | 0x3400..=0x9FFF | 0xF900..=0xFAFF | 0xFF00..=0xFFEF => self.han = true,
                _ => {}
            }
        }
    }
}

/// CJK fonts weigh 10-20 MB each, so they are only loaded once a song actually needs them.
pub fn install_fonts(ctx: &egui::Context, need: Scripts) {
    let mut fonts = FontDefinitions::default();
    let defaults = fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    let win = r"C:\Windows\Fonts\";
    let mut load = |name: &str, paths: &[String]| -> Option<String> {
        let bytes = paths.iter().find_map(|p| fs::read(p).ok())?;
        let mut data = FontData::from_owned(bytes);
        if name == "jp" {
            // Yu Gothic's metrics place its glyphs a third of an em too high next to Latin text.
            data.tweak.y_offset_factor = 0.33;
        }
        fonts.font_data.insert(name.into(), data);
        Some(name.into())
    };
    let mut reg: Vec<String> = Vec::new();
    let mut bld: Vec<String> = Vec::new();
    reg.extend(load("app_regular", &[r"assets\fonts\Satoshi-Regular.ttf".into()]));
    bld.extend(load("app_bold", &[r"assets\fonts\Satoshi-Bold.ttf".into()]));
    // Segoe covers Cyrillic, Greek, Vietnamese, ... which Satoshi lacks.
    reg.extend(load("segoe", &[format!("{win}segoeui.ttf"), format!("{win}arial.ttf")]));
    bld.extend(load("segoe_bold", &[format!("{win}segoeuib.ttf"), format!("{win}arialbd.ttf")]));
    // Japanese first when kana is present: shared Han glyphs differ between the two fonts.
    let mut cjk = Vec::new();
    if need.kana {
        cjk.extend(load("jp", &[format!("{win}YuGothB.ttc"), format!("{win}YuGothM.ttc"), format!("{win}msgothic.ttc")]));
    }
    if need.han {
        cjk.extend(load("zh", &[format!("{win}msyhbd.ttc"), format!("{win}msyh.ttc")]));
    }
    if need.hangul {
        cjk.extend(load("kr", &[format!("{win}malgunbd.ttf"), format!("{win}malgun.ttf")]));
    }
    for fam in [&mut reg, &mut bld] {
        fam.extend(cjk.iter().cloned());
        fam.extend(defaults.iter().cloned());
    }
    fonts.families.insert(FontFamily::Proportional, reg);
    fonts.families.insert(FontFamily::Name("bold".into()), bld);
    ctx.set_fonts(fonts);
}

// --- Text ---

#[derive(Clone, Copy, Default)]
pub struct TextFx {
    /// 0..1, soft drop shadow plus halo so text stays readable on bright scenes.
    pub shadow: f32,
    pub outline: f32,
    pub glow: Option<Color32>,
    /// Defocus radius in points; 0 = sharp.
    pub defocus: f32,
}

/// Draws a galley centred on `center`, scaled as a mesh. Scaling the mesh instead of the font size
/// keeps animation frames from rasterising every glyph again at every intermediate size.
pub fn text(p: &Painter, galley: Arc<Galley>, center: Pos2, scale: f32, color: Color32, scale_fx: f32, fx: TextFx) {
    if color.a() < 3 {
        return;
    }
    let size = galley.size();
    let galley_min = galley.rect.min.to_vec2();
    let mut shape = Shape::Text(TextShape::new(Pos2::ZERO, galley, color));
    let pos = center - (galley_min + size * 0.5) * scale;
    if (scale - 1.0).abs() > 0.001 {
        shape.transform(TSTransform::new(pos.to_vec2(), scale));
    } else {
        shape.translate(pos.to_vec2());
    }
    let Shape::Text(shape) = shape else { return };
    let copy = |dx: f32, dy: f32, col: Color32| {
        let mut s = shape.clone();
        s.pos += Vec2::new(dx, dy) * scale_fx;
        s.override_text_color = Some(col);
        p.add(s);
    };
    let ring = |r: f32, n: usize, col: Color32| {
        for i in 0..n {
            let a = i as f32 / n as f32 * std::f32::consts::TAU + 0.4;
            copy(a.cos() * r, a.sin() * r, col);
        }
    };
    let alpha = color.a() as f32 / 255.0;
    if fx.shadow > 0.02 {
        ring(1.7, 5, rgba([0; 3], 0.16 * fx.shadow * alpha));
        copy(0.0, 1.5, rgba([0; 3], 0.62 * fx.shadow * alpha));
    }
    if fx.outline > 0.02 {
        ring(1.0, 8, rgba([0; 3], 0.42 * fx.outline * alpha));
    }
    if let Some(g) = fx.glow {
        ring(1.4, 6, g);
        ring(3.2, 8, g.gamma_multiply(0.45));
    }
    if fx.defocus > 0.05 {
        let soft = color.gamma_multiply(0.17);
        ring(fx.defocus, 7, soft);
        ring(fx.defocus * 0.5, 4, soft);
        p.add(shape);
        return;
    }
    p.add(shape);
}

/// Karaoke fill: glyphs left of `t` (0..1) are `lit`, the rest `dim`, with a soft moving edge.
pub fn sweep(galley: &Arc<Galley>, t: f32, dim: Color32, lit: Color32) -> Arc<Galley> {
    let mut g = Galley::clone(galley);
    let soft = (g.size().y * 0.45).max(4.0);
    let head = t * (g.size().x + soft) - soft * 0.5;
    for row in &mut g.rows {
        for v in &mut row.visuals.mesh.vertices {
            v.color = mix_col(lit, dim, smoothstep((v.pos.x - head) / soft + 0.5));
        }
    }
    Arc::new(g)
}

// --- Surfaces ---

/// Blurred backdrop texture plus the window area (in points) it covers.
pub struct Backplate {
    pub tex: TextureHandle,
    pub area: Rect,
    /// 0..1, fades the first picture in instead of popping.
    pub fade: f32,
}

impl Backplate {
    fn uv(&self, p: Pos2) -> Pos2 {
        let r = (p - self.area.min) / self.area.size().max(Vec2::splat(1.0));
        Pos2::new(r.x, r.y)
    }
}

pub struct Glass<'a> {
    pub back: Option<&'a Backplate>,
    pub tint: [u8; 3],
    pub tint_a: f32,
    pub outline: Option<[u8; 3]>,
    pub sheen: bool,
    pub alpha: f32,
}

pub fn glass_rect(p: &Painter, rect: Rect, radius: f32, g: &Glass) {
    let rounding = Rounding::same(radius.min(rect.height() * 0.5));
    if g.alpha < 0.01 {
        return;
    }
    // A shadow below a see-through panel would only darken it.
    if g.back.is_some() || g.tint_a > 0.5 {
        let mut sh = RectShape::filled(rect.translate(Vec2::new(0.0, 2.0)), rounding, rgba([0; 3], 0.30 * g.alpha));
        sh.blur_width = 12.0;
        p.add(sh);
    }
    if let Some(b) = g.back {
        let mut s = RectShape::filled(rect, rounding, rgba([255; 3], g.alpha * b.fade));
        s.fill_texture_id = b.tex.id();
        s.uv = Rect::from_min_max(b.uv(rect.min), b.uv(rect.max));
        p.add(s);
    }
    if g.tint_a > 0.0 {
        p.rect_filled(rect, rounding, rgba(g.tint, g.tint_a * g.alpha));
    }
    if g.sheen {
        // Light catching the upper rim of the glass, fading out towards the middle.
        for i in 0..4 {
            let cut = Rect::from_min_max(rect.min, Pos2::new(rect.max.x, rect.min.y + rect.height() * (0.18 + 0.13 * i as f32)));
            p.with_clip_rect(cut.expand(1.0)).rect_stroke(
                rect.shrink(1.0),
                rounding,
                Stroke::new(1.0_f32, rgba([255; 3], 0.07 * g.alpha)),
            );
        }
    }
    if let Some(c) = g.outline {
        p.rect_stroke(rect, rounding, Stroke::new(1.0_f32, rgba(c, 0.24 * g.alpha)));
    }
}

/// Borderless mist: opacity falls off smoothly towards the rounded edge.
pub fn feather_rect(p: &Painter, rect: Rect, g: &Glass) {
    const NX: u32 = 48;
    const NY: u32 = 24;
    let r = (rect.height() * 0.5).min(rect.width() * 0.5).max(1.0);
    let layer = |tex: TextureId, col: Color32, uv: &dyn Fn(Pos2) -> Pos2| {
        let mut m = Mesh::with_texture(tex);
        for y in 0..=NY {
            for x in 0..=NX {
                let pos = rect.min + rect.size() * Vec2::new(x as f32 / NX as f32, y as f32 / NY as f32);
                let dx = (rect.min.x + r - pos.x).max(pos.x - rect.max.x + r).max(0.0);
                let dy = (pos.y - rect.center().y).abs();
                let fall = 1.0 - smoothstep(((dx * dx + dy * dy).sqrt() / r - 0.42) / 0.58);
                m.vertices.push(Vertex { pos, uv: uv(pos), color: col.gamma_multiply(fall) });
            }
        }
        for y in 0..NY {
            for x in 0..NX {
                let i = y * (NX + 1) + x;
                m.add_triangle(i, i + 1, i + NX + 1);
                m.add_triangle(i + 1, i + NX + 2, i + NX + 1);
            }
        }
        p.add(Shape::mesh(m));
    };
    if let Some(b) = g.back {
        layer(b.tex.id(), rgba([255; 3], g.alpha * b.fade), &|q| b.uv(q));
    }
    layer(TextureId::default(), rgba(g.tint, g.tint_a * g.alpha), &|_| egui::epaint::WHITE_UV);
}

// --- Icons ---

#[derive(Clone, Copy, PartialEq)]
pub enum Icon {
    Prev,
    Next,
    Play,
    Pause,
    Studio,
    Close,
    Note,
}

pub fn icon(p: &Painter, kind: Icon, c: Pos2, k: f32, col: Color32) {
    let at = |x: f32, y: f32| c + Vec2::new(x, y) * k;
    let tri = |a: Pos2, b: Pos2, d: Pos2| p.add(Shape::convex_polygon(vec![a, b, d], col, Stroke::NONE));
    let bar = |x: f32, y: f32, w: f32, h: f32, r: f32| {
        p.rect_filled(Rect::from_center_size(at(x, y), Vec2::new(w, h) * k), Rounding::same(r * k), col)
    };
    match kind {
        Icon::Prev => {
            bar(-4.2, 0.0, 1.8, 9.5, 0.9);
            tri(at(-2.2, 0.0), at(4.8, -4.8), at(4.8, 4.8));
        }
        Icon::Next => {
            tri(at(2.2, 0.0), at(-4.8, 4.8), at(-4.8, -4.8));
            bar(4.2, 0.0, 1.8, 9.5, 0.9);
        }
        Icon::Play => {
            tri(at(-3.3, -5.2), at(5.2, 0.0), at(-3.3, 5.2));
        }
        Icon::Pause => {
            bar(-2.7, 0.0, 2.6, 9.6, 1.0);
            bar(2.7, 0.0, 2.6, 9.6, 1.0);
        }
        Icon::Studio => {
            let f = Rect::from_center_size(c, Vec2::new(12.0, 10.2) * k);
            p.rect_stroke(f, Rounding::same(2.4 * k), Stroke::new(1.4 * k, col));
            p.line_segment([at(-5.2, -1.9), at(5.2, -1.9)], Stroke::new(1.1 * k, col));
            bar(-2.45, 2.0, 1.5, 2.8, 0.5);
            bar(0.05, 1.4, 1.5, 4.0, 0.5);
            bar(2.55, 2.3, 1.5, 2.2, 0.5);
        }
        Icon::Close => {
            let s = Stroke::new(1.65 * k, col);
            p.line_segment([at(-4.2, -4.2), at(4.2, 4.2)], s);
            p.line_segment([at(4.2, -4.2), at(-4.2, 4.2)], s);
        }
        Icon::Note => {
            p.circle_filled(at(-3.5, 4.5), 2.7 * k, col);
            p.circle_filled(at(4.2, 3.2), 2.7 * k, col);
            p.line_segment([at(-1.3, 4.5), at(-1.3, -5.5)], Stroke::new(1.8 * k, col));
            p.line_segment([at(6.4, 3.2), at(6.4, -6.8)], Stroke::new(1.8 * k, col));
            p.line_segment([at(-1.8, -5.5), at(6.9, -6.8)], Stroke::new(2.4 * k, col));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cjk_glyphs_sit_on_the_latin_line() {
        let ctx = egui::Context::default();
        install_fonts(&ctx, Scripts { han: true, kana: true, hangul: true });
        let mut out = Vec::new();
        let _ = ctx.run(Default::default(), |ctx| {
            let mid = |s: &str| {
                ctx.fonts(|f| f.layout_no_wrap(s.into(), bold(40.0), Color32::WHITE)).mesh_bounds.center().y / 40.0
            };
            let latin = mid("H");
            out = ["\u{56fd}", "\u{3042}", "\u{8fd9}", "\u{d55c}"].map(|s| (s, mid(s) - latin)).to_vec();
        });
        println!("{out:?}");
        assert!(out.iter().all(|(_, d)| d.abs() < 0.06), "{out:?}");
    }
}
