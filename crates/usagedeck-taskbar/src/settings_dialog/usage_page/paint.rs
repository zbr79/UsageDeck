//! Draws the Usage page with Direct2D shapes. Only what lies in the part being repainted is drawn;
//! text formats and the shapes of the limit lines are kept between repaints.

use super::tips::{Hover, LINE_H, PAD_X, PAD_Y, SIZE, TOTAL_GAP};
use super::view::{Align, Fill, Ink, Plot, Shape, Style, Target, UsageView};
use crate::settings_dialog::layout::{Action, DipRect};
use crate::settings_dialog::theme::{rgb, rgba, with_alpha, SettingsPalette};
use std::collections::HashMap;
use std::rc::Rc;
use usagedeck_core::view::ProviderKind;
use windows::core::{w, Result};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_COLOR_F, D2D1_FIGURE_BEGIN_FILLED, D2D1_FIGURE_BEGIN_HOLLOW, D2D1_FIGURE_END_CLOSED,
    D2D1_FIGURE_END_OPEN,
};
use windows::Win32::Graphics::Direct2D::{
    ID2D1Brush, ID2D1DCRenderTarget, ID2D1Factory, ID2D1PathGeometry, ID2D1SolidColorBrush,
    ID2D1StrokeStyle, D2D1_ANTIALIAS_MODE_ALIASED, D2D1_BRUSH_PROPERTIES, D2D1_CAP_STYLE_FLAT,
    D2D1_CAP_STYLE_ROUND, D2D1_DASH_STYLE_CUSTOM, D2D1_DASH_STYLE_SOLID,
    D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_ELLIPSE, D2D1_LINE_JOIN_ROUND, D2D1_ROUNDED_RECT,
    D2D1_STROKE_STYLE_PROPERTIES,
};
use windows::Win32::Graphics::DirectWrite::{
    IDWriteFactory, IDWriteTextFormat, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_LINE_SPACING_METHOD_UNIFORM,
    DWRITE_MEASURING_MODE_NATURAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_PARAGRAPH_ALIGNMENT_NEAR, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
    DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER,
    DWRITE_WORD_WRAPPING_NO_WRAP, DWRITE_WORD_WRAPPING_WRAP,
};

/// How far the shadow of the tooltip reaches.
const SHADOW: f32 = 14.0;

/// The colour of a tool: the same on every page of every theme, and told apart by colour-blind
/// people from its neighbours in `usage::STACK_ORDER`. Never used for text.
pub fn tool_color(tool: ProviderKind, light: bool) -> D2D1_COLOR_F {
    match (tool, light) {
        (ProviderKind::Codex, false) => rgb(0x33, 0x8c, 0xed),
        (ProviderKind::Codex, true) => rgb(0x25, 0x7d, 0xe0),
        (ProviderKind::Claude, false) => rgb(0xe7, 0x66, 0x24),
        (ProviderKind::Claude, true) => rgb(0xf4, 0x72, 0x30),
        (ProviderKind::Cursor, false) => rgb(0x00, 0xa8, 0x88),
        (ProviderKind::Cursor, true) => rgb(0x00, 0xb8, 0x94),
        (ProviderKind::Copilot, false) => rgb(0xd2, 0x8e, 0x05),
        (ProviderKind::Copilot, true) => rgb(0xf2, 0xa6, 0x00),
        (ProviderKind::OpenCode, false) => rgb(0xe2, 0x4d, 0x8b),
        (ProviderKind::OpenCode, true) => rgb(0xee, 0x7f, 0xac),
        (ProviderKind::Antigravity, false) => rgb(0x0a, 0xac, 0x23),
        (ProviderKind::Antigravity, true) => rgb(0x00, 0x8a, 0x17),
        (ProviderKind::Grok, false) => rgb(0x98, 0x87, 0xef),
        (ProviderKind::Grok, true) => rgb(0x6a, 0x4c, 0xe2),
    }
}

const PARTS_DARK: [D2D1_COLOR_F; 5] = [
    rgb(0xc9, 0xf7, 0xe3),
    rgb(0x5e, 0xe9, 0xb5),
    rgb(0x00, 0xa8, 0x73),
    rgb(0x0b, 0x5d, 0x45),
    rgb(0x71, 0x78, 0x86),
];
const PARTS_LIGHT: [D2D1_COLOR_F; 5] = [
    rgb(0x0b, 0x5d, 0x45),
    rgb(0x00, 0x99, 0x66),
    rgb(0x5c, 0xc9, 0xa3),
    rgb(0xb5, 0xe8, 0xd5),
    rgb(0x9a, 0xa1, 0xad),
];
const HEAT_DARK: [D2D1_COLOR_F; 4] = [
    rgb(0x0c, 0x4a, 0x38),
    rgb(0x0b, 0x74, 0x55),
    rgb(0x00, 0xa8, 0x73),
    rgb(0x5e, 0xe9, 0xb5),
];
const HEAT_LIGHT: [D2D1_COLOR_F; 4] = [
    rgb(0xbf, 0xe9, 0xd9),
    rgb(0x6f, 0xcf, 0xae),
    rgb(0x16, 0xa0, 0x77),
    rgb(0x07, 0x5e, 0x45),
];

fn fill_color(fill: Fill, pal: &SettingsPalette) -> D2D1_COLOR_F {
    match fill {
        Fill::Rule => pal.card_border,
        Fill::Grid if pal.is_light => rgba(15, 23, 42, 0.07),
        Fill::Grid => rgba(255, 255, 255, 0.07),
        Fill::Track => pal.track,
        Fill::Skeleton => with_alpha(pal.track, 0.5),
        Fill::Accent => pal.accent,
        Fill::Tool(tool) => tool_color(tool, pal.is_light),
        Fill::Part(i) => {
            let ramp = if pal.is_light { PARTS_LIGHT } else { PARTS_DARK };
            ramp[i.min(4)]
        }
        // Nothing used: just off the card, in the grey of the skin.
        Fill::Heat(0) => match (pal.is_light, pal.is_gemini_gem) {
            (false, true) => rgb(0x26, 0x2a, 0x32),
            (true, true) => rgb(0xec, 0xef, 0xf3),
            (false, false) => rgb(0x38, 0x38, 0x3a),
            (true, false) => rgb(0xe9, 0xe9, 0xeb),
        },
        Fill::Heat(i) => {
            let ramp = if pal.is_light { HEAT_LIGHT } else { HEAT_DARK };
            ramp[(i - 1).min(3)]
        }
    }
}

fn ink_color(ink: Ink, pal: &SettingsPalette) -> D2D1_COLOR_F {
    match ink {
        Ink::Text => pal.text,
        Ink::Secondary => pal.text_secondary,
        Ink::Muted => pal.muted,
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct FormatKey {
    /// Tenths of a DIP.
    size: u32,
    bold: bool,
    align: u8,
    line_h: u32,
}

/// The shapes of one limit chart.
struct PlotShapes {
    lines: Vec<(ID2D1PathGeometry, ID2D1PathGeometry)>,
}

#[derive(Default)]
pub struct UsagePainter {
    formats: HashMap<FormatKey, IDWriteTextFormat>,
    dashes: Option<ID2D1StrokeStyle>,
    round: Option<ID2D1StrokeStyle>,
    /// For the view they were made from.
    plots: Option<(Rc<UsageView>, Vec<PlotShapes>)>,
}

/// What one repaint draws on and with.
pub struct Canvas<'a> {
    pub rt: &'a ID2D1DCRenderTarget,
    pub d2d: &'a ID2D1Factory,
    pub dwrite: &'a IDWriteFactory,
    pub pal: &'a SettingsPalette,
    /// Device pixels per DIP.
    pub scale: f32,
    /// The part of the window that is repainted.
    pub part: DipRect,
}

fn touches(a: DipRect, b: DipRect) -> bool {
    a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h
}

/// The rectangle a repaint has to cover to show or remove `hover`, in window coordinates: the
/// lit part and the tooltip.
pub fn hover_parts(hover: &Hover, scroll: f32) -> [DipRect; 2] {
    let grow = |r: DipRect, by: f32| {
        DipRect::new(r.x - by, r.y - by, r.w + 2.0 * by, r.h + 2.0 * by)
    };
    [
        grow(hover.mark.offset_y(-scroll), 7.0),
        grow(hover.tip_rect, SHADOW + 6.0),
    ]
}

// `windows` does not name its point and matrix types, so they are taken from structs that have one.

fn dot(x: f32, y: f32, radius: f32) -> D2D1_ELLIPSE {
    let mut e = D2D1_ELLIPSE {
        radiusX: radius,
        radiusY: radius,
        ..Default::default()
    };
    e.point.X = x;
    e.point.Y = y;
    e
}

impl Canvas<'_> {
    fn brush(&self, color: D2D1_COLOR_F) -> Result<ID2D1SolidColorBrush> {
        // SAFETY: `rt` is inside an active BeginDraw/EndDraw pair, as for all drawing below.
        unsafe { self.rt.CreateSolidColorBrush(&color, None) }
    }

    fn fill(&self, brush: &ID2D1SolidColorBrush, r: DipRect, radius: f32, color: D2D1_COLOR_F) {
        // SAFETY: see `brush`.
        unsafe {
            brush.SetColor(&color);
            if radius > 0.0 {
                let rounded = D2D1_ROUNDED_RECT {
                    rect: r.to_d2d(),
                    radiusX: radius,
                    radiusY: radius,
                };
                self.rt.FillRoundedRectangle(&rounded, brush);
            } else {
                self.rt.FillRectangle(&r.to_d2d(), brush);
            }
        }
    }

    /// A border inside `r`, on whole pixels.
    fn border(&self, brush: &ID2D1SolidColorBrush, r: DipRect, radius: f32, color: D2D1_COLOR_F) {
        let width = self.scale.floor().max(1.0) / self.scale;
        let rounded = D2D1_ROUNDED_RECT {
            rect: DipRect::new(r.x + width / 2.0, r.y + width / 2.0, r.w - width, r.h - width)
                .to_d2d(),
            radiusX: radius - width / 2.0,
            radiusY: radius - width / 2.0,
        };
        // SAFETY: see `brush`.
        unsafe {
            brush.SetColor(&color);
            self.rt
                .DrawRoundedRectangle(&rounded, brush, width, None::<&ID2D1StrokeStyle>);
        }
    }
}

impl UsagePainter {
    /// The page itself. `scroll` must be a whole number of device pixels.
    pub fn paint(
        &mut self,
        c: &Canvas<'_>,
        view: &Rc<UsageView>,
        hover: Option<&Hover>,
        lit: Option<&Action>,
        scroll: f32,
    ) -> Result<()> {
        let brush = c.brush(c.pal.text)?;
        for item in &view.items {
            let r = item.rect.offset_y(-scroll);
            if !touches(r, c.part) {
                continue;
            }
            let color = |fill: Fill| with_alpha(fill_color(fill, c.pal), item.alpha);
            match &item.shape {
                Shape::Card => {
                    c.fill(&brush, r, 8.0, c.pal.card);
                    c.border(&brush, r, 8.0, c.pal.card_border);
                }
                Shape::Badge => {
                    c.fill(&brush, r, r.h / 2.0, c.pal.surface);
                    c.border(&brush, r, r.h / 2.0, c.pal.border);
                }
                Shape::Rect(fill, radius) => c.fill(&brush, r, *radius, color(*fill)),
                Shape::Top(fill, radius) => {
                    // The lower corners stay square: they are drawn below the edge and cut off.
                    // SAFETY: balanced clip inside an active BeginDraw/EndDraw pair.
                    unsafe {
                        c.rt.PushAxisAlignedClip(&r.to_d2d(), D2D1_ANTIALIAS_MODE_ALIASED);
                        let below = DipRect::new(r.x, r.y, r.w, r.h + 2.0 * radius);
                        c.fill(&brush, below, *radius, color(*fill));
                        c.rt.PopAxisAlignedClip();
                    }
                }
                Shape::Hollow(fill, radius) => c.border(&brush, r, *radius, color(*fill)),
                Shape::Triangle { up } => {
                    let shape = triangle(c.d2d, r, *up)?;
                    // SAFETY: drawing inside an active BeginDraw/EndDraw pair.
                    unsafe {
                        brush.SetColor(&c.pal.text);
                        c.rt.FillGeometry(&shape, &brush, None::<&ID2D1Brush>);
                    }
                }
                Shape::Text(text, style) => {
                    let ink = with_alpha(ink_color(style.ink, c.pal), item.alpha);
                    self.text(c, &brush, text, style, r, ink)?;
                }
                Shape::Hover(action) => {
                    if matches!(lit, Some(Action::Usage(a)) if a == action) {
                        c.fill(&brush, r, 5.0, c.pal.nav_hover);
                    }
                }
                Shape::ColumnLight => {
                    if let Some(h) = hover.filter(|h| matches!(h.target, Target::Slot(_))) {
                        let mark = h.mark.offset_y(-scroll);
                        c.fill(&brush, mark, 0.0, fill_color(Fill::Grid, c.pal));
                    }
                }
                Shape::Plot(i) => self.plot(c, &brush, view, *i, scroll)?,
            }
        }
        if let Some(h) = hover {
            let mark = h.mark.offset_y(-scroll);
            match h.target {
                Target::Slot(_) => {}
                Target::Day(_) | Target::Hour(..) => {
                    // The zone reaches over the gap to the next cell; the outline does not.
                    let gap = (2.0 * c.scale).round() / c.scale;
                    let cell = DipRect::new(mark.x, mark.y, mark.w - gap, mark.h - gap);
                    c.border(&brush, cell, 2.0, c.pal.text);
                }
                Target::Limit(_) => {
                    c.fill(&brush, mark, 0.0, with_alpha(c.pal.muted, 0.6));
                    let tool = h.tip.rows.first().and_then(|r| r.tool);
                    if let (Some((x, y)), Some(tool)) = (h.dot, tool) {
                        self.dot(c, &brush, x, y - scroll, tool_color(tool, c.pal.is_light));
                    }
                }
            }
        }
        Ok(())
    }

    /// The tooltip, over everything else.
    pub fn paint_tip(&mut self, c: &Canvas<'_>, hover: &Hover) -> Result<()> {
        let snap = |v: f32| (v * c.scale).round() / c.scale;
        let r = hover.tip_rect;
        let r = DipRect::new(snap(r.x), snap(r.y), snap(r.w), snap(r.h));
        let brush = c.brush(c.pal.text)?;
        let rings = 7;
        for i in 0..rings {
            let by = SHADOW * (1.0 - i as f32 / rings as f32);
            let ring = DipRect::new(r.x - by, r.y - by + 4.0, r.w + 2.0 * by, r.h + 2.0 * by);
            let alpha = if c.pal.is_light { 0.018 } else { 0.05 };
            c.fill(&brush, ring, 8.0 + by, rgba(0, 0, 0, alpha));
        }
        c.fill(&brush, r, 8.0, c.pal.surface);
        c.border(&brush, r, 8.0, c.pal.border);

        let (x, w) = (r.x + PAD_X, r.w - 2.0 * PAD_X);
        let mut y = r.y + PAD_Y;
        let plain = Style {
            size: SIZE,
            bold: false,
            ink: Ink::Text,
            align: Align::Left,
            wrap: None,
        };
        let bold = Style { bold: true, ..plain };
        let right = |s: Style| Style {
            align: Align::Right,
            ..s
        };
        let line = |y: f32| DipRect::new(x, y, w, LINE_H);
        self.text(c, &brush, &hover.tip.title, &bold, line(y), c.pal.text)?;
        y += LINE_H;
        for row in &hover.tip.rows {
            let mut from = x;
            if let Some(tool) = row.tool {
                let square = DipRect::new(x, snap(y + 4.0), 10.0, 10.0);
                c.fill(&brush, square, 3.0, tool_color(tool, c.pal.is_light));
                from += 18.0;
            }
            let ink = if row.value.is_empty() { c.pal.muted } else { c.pal.text };
            let label = DipRect::new(from, y, x + w - from, LINE_H);
            self.text(c, &brush, &row.label, &plain, label, ink)?;
            self.text(c, &brush, &row.value, &right(plain), line(y), c.pal.text)?;
            y += LINE_H;
        }
        if let Some(total) = &hover.tip.total {
            y += TOTAL_GAP;
            let height = c.scale.floor().max(1.0) / c.scale;
            c.fill(&brush, DipRect::new(x, snap(y), w, height), 0.0, c.pal.border);
            y += TOTAL_GAP;
            self.text(c, &brush, "Total", &bold, line(y), c.pal.text)?;
            self.text(c, &brush, total, &right(bold), line(y), c.pal.text)?;
        }
        Ok(())
    }

    fn text(
        &mut self,
        c: &Canvas<'_>,
        brush: &ID2D1SolidColorBrush,
        text: &str,
        style: &Style,
        r: DipRect,
        color: D2D1_COLOR_F,
    ) -> Result<()> {
        if text.is_empty() {
            return Ok(());
        }
        let format = self.format(c.dwrite, style)?;
        let wide: Vec<u16> = text.encode_utf16().collect();
        // SAFETY: drawing inside an active BeginDraw/EndDraw pair.
        unsafe {
            brush.SetColor(&color);
            c.rt.DrawText(
                &wide,
                &format,
                &r.to_d2d(),
                brush,
                D2D1_DRAW_TEXT_OPTIONS_NONE,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
        Ok(())
    }

    fn format(&mut self, dwrite: &IDWriteFactory, style: &Style) -> Result<IDWriteTextFormat> {
        let key = FormatKey {
            size: (style.size * 10.0).round() as u32,
            bold: style.bold,
            align: style.align as u8,
            line_h: (style.wrap.unwrap_or(0.0) * 10.0).round() as u32,
        };
        if let Some(format) = self.formats.get(&key) {
            return Ok(format.clone());
        }
        // SAFETY: DirectWrite COM calls with valid static strings.
        let format = unsafe {
            let format = dwrite.CreateTextFormat(
                w!("Segoe UI"),
                None,
                if style.bold {
                    DWRITE_FONT_WEIGHT_SEMI_BOLD
                } else {
                    DWRITE_FONT_WEIGHT_NORMAL
                },
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                style.size,
                w!("en-us"),
            )?;
            format.SetTextAlignment(match style.align {
                Align::Left => DWRITE_TEXT_ALIGNMENT_LEADING,
                Align::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
                Align::Right => DWRITE_TEXT_ALIGNMENT_TRAILING,
            })?;
            if let Some(line_h) = style.wrap {
                format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR)?;
                format.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP)?;
                format.SetLineSpacing(
                    DWRITE_LINE_SPACING_METHOD_UNIFORM,
                    line_h,
                    line_h * 0.5 + style.size * 0.35,
                )?;
            } else {
                format.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
                format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
                let sign = dwrite.CreateEllipsisTrimmingSign(&format)?;
                let trimming = DWRITE_TRIMMING {
                    granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                    ..Default::default()
                };
                format.SetTrimming(&trimming, &sign)?;
            }
            format
        };
        self.formats.insert(key, format.clone());
        Ok(format)
    }

    fn dot(&self, c: &Canvas<'_>, brush: &ID2D1SolidColorBrush, x: f32, y: f32, color: D2D1_COLOR_F) {
        // SAFETY: drawing inside an active BeginDraw/EndDraw pair.
        unsafe {
            brush.SetColor(&c.pal.card);
            c.rt.FillEllipse(&dot(x, y, 5.5), brush);
            brush.SetColor(&color);
            c.rt.FillEllipse(&dot(x, y, 3.5), brush);
        }
    }

    fn plot(
        &mut self,
        c: &Canvas<'_>,
        brush: &ID2D1SolidColorBrush,
        view: &Rc<UsageView>,
        index: usize,
        scroll: f32,
    ) -> Result<()> {
        let Some(plot) = view.plots.get(index) else {
            return Ok(());
        };
        let (dashes, round) = self.strokes(c.d2d)?;
        if !matches!(&self.plots, Some((of, _)) if Rc::ptr_eq(of, view)) {
            let shapes: Result<Vec<_>> =
                view.plots.iter().map(|p| plot_shapes(c.d2d, p)).collect();
            self.plots = Some((view.clone(), shapes?));
        }
        let color = tool_color(plot.tool, c.pal.is_light);
        // SAFETY: drawing inside an active BeginDraw/EndDraw pair; the transform is put back.
        unsafe {
            brush.SetColor(&with_alpha(c.pal.muted, 0.55));
            for ((x0, y0), (x1, y1)) in &plot.pace {
                let (from, to) = (dot(*x0, y0 - scroll, 0.0), dot(*x1, y1 - scroll, 0.0));
                c.rt.DrawLine(from.point, to.point, brush, 1.0, &dashes);
            }
            let mut before = D2D1_BRUSH_PROPERTIES::default();
            c.rt.GetTransform(&mut before.transform);
            let mut moved = before;
            moved.transform.M32 -= scroll;
            c.rt.SetTransform(&moved.transform);
            if let Some((_, shapes)) = &self.plots {
                for (area, line) in &shapes[index].lines {
                    brush.SetColor(&with_alpha(color, 0.12));
                    c.rt.FillGeometry(area, brush, None::<&ID2D1Brush>);
                    brush.SetColor(&color);
                    c.rt.DrawGeometry(line, brush, 2.0, &round);
                }
            }
            c.rt.SetTransform(&before.transform);
        }
        if let Some((x, y)) = plot.dot {
            let x = x.min(plot.rect.x + plot.rect.w - 3.0);
            self.dot(c, brush, x, y - scroll, color);
        }
        Ok(())
    }

    fn strokes(&mut self, d2d: &ID2D1Factory) -> Result<(ID2D1StrokeStyle, ID2D1StrokeStyle)> {
        let make = |dashes: Option<&[f32]>| {
            let cap = if dashes.is_some() {
                D2D1_CAP_STYLE_FLAT
            } else {
                D2D1_CAP_STYLE_ROUND
            };
            let props = D2D1_STROKE_STYLE_PROPERTIES {
                startCap: cap,
                endCap: cap,
                dashCap: cap,
                lineJoin: D2D1_LINE_JOIN_ROUND,
                miterLimit: 10.0,
                dashStyle: if dashes.is_some() {
                    D2D1_DASH_STYLE_CUSTOM
                } else {
                    D2D1_DASH_STYLE_SOLID
                },
                dashOffset: 0.0,
            };
            // SAFETY: plain factory call; the dashes outlive it.
            unsafe { d2d.CreateStrokeStyle(&props, dashes) }
        };
        if self.dashes.is_none() {
            self.dashes = Some(make(Some(&[3.0, 4.0]))?);
        }
        if self.round.is_none() {
            self.round = Some(make(None)?);
        }
        match (&self.dashes, &self.round) {
            (Some(d), Some(r)) => Ok((d.clone(), r.clone())),
            _ => Err(windows::Win32::Foundation::E_FAIL.into()),
        }
    }
}

/// A path through `points`, closed and filled or an open line.
fn path(d2d: &ID2D1Factory, points: &[(f32, f32)], closed: bool) -> Result<ID2D1PathGeometry> {
    // SAFETY: a new geometry, filled through its own sink, which is closed before use.
    unsafe {
        let geometry = d2d.CreatePathGeometry()?;
        let sink = geometry.Open()?;
        let points: Vec<_> = points.iter().map(|(x, y)| dot(*x, *y, 0.0).point).collect();
        if let [first, rest @ ..] = points.as_slice() {
            let (begin, end) = if closed {
                (D2D1_FIGURE_BEGIN_FILLED, D2D1_FIGURE_END_CLOSED)
            } else {
                (D2D1_FIGURE_BEGIN_HOLLOW, D2D1_FIGURE_END_OPEN)
            };
            sink.BeginFigure(*first, begin);
            sink.AddLines(rest);
            sink.EndFigure(end);
        }
        sink.Close()?;
        Ok(geometry)
    }
}

fn triangle(d2d: &ID2D1Factory, r: DipRect, up: bool) -> Result<ID2D1PathGeometry> {
    let (tip, base) = if up { (r.y, r.y + r.h) } else { (r.y + r.h, r.y) };
    let points = [(r.x + r.w / 2.0, tip), (r.x + r.w, base), (r.x, base)];
    path(d2d, &points, true)
}

fn plot_shapes(d2d: &ID2D1Factory, plot: &Plot) -> Result<PlotShapes> {
    let base = plot.rect.y + plot.rect.h;
    let mut lines = Vec::new();
    for line in plot.lines.iter().filter(|l| l.len() > 1) {
        let mut area = line.clone();
        area.push((line[line.len() - 1].0, base));
        area.push((line[0].0, base));
        lines.push((path(d2d, &area, true)?, path(d2d, line, false)?));
    }
    Ok(PlotShapes { lines })
}
