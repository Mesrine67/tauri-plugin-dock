// SPDX-License-Identifier: GPL-3.0-or-later
//! Experimental offscreen Direct2D/DirectWrite software raster with WIC PBGRA readback.
//! No window, presentation, GPU device, or compositor is created. This is a
//! rendering qualification primitive, not the live Dock renderer.

use super::{folder::IconPixels, paint::DipRect, window::StaApartment};
use std::{fmt, sync::Arc};
use windows::{
    core::w,
    Win32::{
        Graphics::{
            Direct2D::{
                Common::{
                    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_RECT_F,
                    D2D_SIZE_U,
                },
                D2D1CreateFactory, ID2D1Bitmap, ID2D1Factory, ID2D1SolidColorBrush,
                D2D1_ANTIALIAS_MODE_ALIASED, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                D2D1_BITMAP_PROPERTIES, D2D1_DRAW_TEXT_OPTIONS_CLIP,
                D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_RENDER_TARGET_PROPERTIES,
                D2D1_RENDER_TARGET_TYPE_SOFTWARE, D2D1_ROUNDED_RECT,
                D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
            },
            DirectWrite::{
                DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, DWRITE_FACTORY_TYPE_SHARED,
                DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_MEASURING_MODE_NATURAL, DWRITE_TEXT_ALIGNMENT_CENTER,
                DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_WORD_WRAPPING_NO_WRAP,
            },
            Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
            Imaging::{
                CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory,
                WICBitmapCacheOnLoad,
            },
        },
        System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER},
    },
};

const MAX_EDGE: u32 = 4096;
const MAX_SHAPES: usize = 1024;
const MAX_ICON_EDGE: u32 = 512;
const MAX_BITMAP_BYTES: usize = 64 * 1024 * 1024;
const MAX_TEXT_UNITS: usize = 1024;
/// Straight (not premultiplied) input color. Direct2D applies the alpha.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Color {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Shape {
    pub rect: DipRect,
    /// Corner radius in logical pixels (DIPs); zero draws a plain rectangle.
    pub radius: f32,
    pub color: Color,
}

/// Owned, validated top-down premultiplied BGRA source. A bounded padded row
/// is supported, and RGB components outside the alpha range are rejected.
pub struct BgraBitmap {
    width: u32,
    height: u32,
    stride: u32,
    pixels: Arc<[u8]>,
}

impl BgraBitmap {
    pub fn new(width: u32, height: u32, stride: u32, pixels: Vec<u8>) -> Result<Self, RasterError> {
        Self::validate(width, height, stride, &pixels)?;
        Ok(Self {
            width,
            height,
            stride,
            pixels: pixels.into_boxed_slice().into(),
        })
    }

    pub(super) fn from_icon(icon: &IconPixels) -> Result<Self, RasterError> {
        let (width, height) = icon.dimensions();
        let stride = icon.stride() as u32;
        Self::validate(width, height, stride, icon.bytes())?;
        Ok(Self {
            width,
            height,
            stride,
            pixels: icon.shared_bytes(),
        })
    }

    fn validate(width: u32, height: u32, stride: u32, pixels: &[u8]) -> Result<(), RasterError> {
        if width == 0 || height == 0 || width > MAX_ICON_EDGE || height > MAX_ICON_EDGE {
            return Err(RasterError::Invalid("invalid bitmap dimensions"));
        }
        let row = width * 4;
        if stride < row
            || stride > MAX_ICON_EDGE * 4
            || !stride.is_multiple_of(4)
            || pixels.len() != (stride * height) as usize
        {
            return Err(RasterError::Invalid("invalid bitmap stride or byte count"));
        }
        if pixels.chunks_exact(stride as usize).any(|line| {
            line[..row as usize]
                .chunks_exact(4)
                .any(|p| p[..3].iter().any(|c| *c > p[3]))
        }) {
            return Err(RasterError::Invalid("bitmap is not premultiplied BGRA"));
        }
        Ok(())
    }
}

/// Commands are rendered in order. Text is clipped to its layout rectangle;
/// bitmap clipping is optional and does not change the destination transform.
#[derive(Clone, Copy)]
pub enum Command<'a> {
    Shape(Shape),
    Stroke {
        shape: Shape,
        width: f32,
    },
    Text {
        rect: DipRect,
        text: &'a str,
        size: f32,
        color: Color,
        centered: bool,
    },
    Bitmap {
        rect: DipRect,
        clip: Option<DipRect>,
        image: &'a BgraBitmap,
        opacity: f32,
    },
}
#[derive(Debug)]
pub struct Raster {
    pub width: u32,
    pub height: u32,
    /// Top-down premultiplied BGRA, four bytes per pixel, no row padding.
    pub pixels: Vec<u8>,
}

#[derive(Debug)]
pub enum RasterError {
    Invalid(&'static str),
    Native(windows::core::Error),
}

impl fmt::Display for RasterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(reason) => f.write_str(reason),
            Self::Native(error) => write!(f, "Direct2D/WIC: {error}"),
        }
    }
}

impl std::error::Error for RasterError {}

impl From<windows::core::Error> for RasterError {
    fn from(error: windows::core::Error) -> Self {
        Self::Native(error)
    }
}

fn native_rect(rect: DipRect) -> D2D_RECT_F {
    D2D_RECT_F {
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
    }
}

fn native_color(color: Color) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: color.r,
        g: color.g,
        b: color.b,
        a: color.a,
    }
}

fn valid_color(color: Color) -> bool {
    [color.r, color.g, color.b, color.a]
        .iter()
        .all(|v| (0.0..=1.0).contains(v))
}

/// Compatibility wrapper for shape-only callers.
pub fn render_shapes(
    apartment: &StaApartment,
    width: u32,
    height: u32,
    dpi: u32,
    shapes: &[Shape],
) -> Result<Raster, RasterError> {
    if shapes.len() > MAX_SHAPES {
        return Err(RasterError::Invalid("invalid shape count"));
    }
    let commands = shapes
        .iter()
        .copied()
        .map(Command::Shape)
        .collect::<Vec<_>>();
    render_commands(apartment, width, height, dpi, &commands)
}

/// Render bounded shapes, text and owned BGRA bitmaps in painter's order on
/// a transparent software target. Native objects never leave the borrowed STA.
pub fn render_commands(
    _apartment: &StaApartment,
    width: u32,
    height: u32,
    dpi: u32,
    commands: &[Command<'_>],
) -> Result<Raster, RasterError> {
    if width == 0 || height == 0 || width > MAX_EDGE || height > MAX_EDGE {
        return Err(RasterError::Invalid("invalid offscreen dimensions"));
    }
    if !(48..=768).contains(&dpi) || commands.len() > MAX_SHAPES {
        return Err(RasterError::Invalid("invalid DPI or command count"));
    }
    let scale = dpi as f32 / 96.0;
    let logical_width = width as f32 / scale;
    let logical_height = height as f32 / scale;
    let valid_rect = |r: DipRect| {
        [r.left, r.top, r.right, r.bottom]
            .iter()
            .all(|v| v.is_finite())
            && r.left >= 0.0
            && r.top >= 0.0
            && r.right > r.left
            && r.bottom > r.top
            && r.right <= logical_width
            && r.bottom <= logical_height
    };
    let mut total_bitmap_bytes = 0usize;
    for command in commands {
        match *command {
            Command::Shape(shape) | Command::Stroke { shape, .. } => {
                let r = shape.rect;
                if !valid_rect(r)
                    || !valid_color(shape.color)
                    || !(0.0..=(r.bottom - r.top).min(r.right - r.left) / 2.0)
                        .contains(&shape.radius)
                {
                    return Err(RasterError::Invalid("invalid shape geometry or color"));
                }
                if let Command::Stroke { width, .. } = *command {
                    if !(0.1..=32.0).contains(&width) {
                        return Err(RasterError::Invalid("invalid stroke width"));
                    }
                }
            }
            Command::Text {
                rect,
                text,
                size,
                color,
                ..
            } => {
                if !valid_rect(rect)
                    || !valid_color(color)
                    || !(6.0..=128.0).contains(&size)
                    || text.encode_utf16().take(MAX_TEXT_UNITS + 1).count() > MAX_TEXT_UNITS
                    || text.contains('\0')
                {
                    return Err(RasterError::Invalid(
                        "invalid text geometry, size or content",
                    ));
                }
            }
            Command::Bitmap {
                rect,
                clip,
                image,
                opacity,
            } => {
                if !valid_rect(rect)
                    || clip.is_some_and(|r| !valid_rect(r))
                    || !(0.0..=1.0).contains(&opacity)
                {
                    return Err(RasterError::Invalid(
                        "invalid bitmap destination, clip or opacity",
                    ));
                }
                total_bitmap_bytes = total_bitmap_bytes
                    .checked_add(image.pixels.len())
                    .filter(|n| *n <= MAX_BITMAP_BYTES)
                    .ok_or(RasterError::Invalid("bitmap command byte budget exceeded"))?;
            }
        }
    }
    // SAFETY: the caller holds a thread-affine STA guard. All returned COM
    // interfaces stay local to this function and are dropped before the guard
    // can be released. Factory uses software WIC; no visible or device objects.
    let (wic, d2d): (IWICImagingFactory, ID2D1Factory) = unsafe {
        (
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?,
            D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?,
        )
    };
    let bitmap = unsafe {
        wic.CreateBitmap(
            width,
            height,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapCacheOnLoad,
        )?
    };
    let properties = D2D1_RENDER_TARGET_PROPERTIES {
        r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: dpi as f32,
        dpiY: dpi as f32,
        ..Default::default()
    };
    let target = unsafe { d2d.CreateWicBitmapRenderTarget(&bitmap, &properties)? };

    // All fallible resources are prepared before BeginDraw. No early return
    // occurs between BeginDraw and EndDraw; clip pushes and pops are paired.
    let text_factory: Option<IDWriteFactory> =
        if commands.iter().any(|c| matches!(c, Command::Text { .. })) {
            Some(unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)? })
        } else {
            None
        };
    enum Prepared {
        Shape {
            rect: D2D_RECT_F,
            radius: f32,
            stroke: Option<f32>,
            brush: ID2D1SolidColorBrush,
        },
        Text {
            rect: D2D_RECT_F,
            text: Vec<u16>,
            format: IDWriteTextFormat,
            brush: ID2D1SolidColorBrush,
        },
        Bitmap {
            rect: D2D_RECT_F,
            clip: Option<D2D_RECT_F>,
            bitmap: ID2D1Bitmap,
            opacity: f32,
        },
    }
    let mut prepared = Vec::with_capacity(commands.len());
    for command in commands {
        prepared.push(match *command {
            Command::Shape(shape) | Command::Stroke { shape, .. } => Prepared::Shape {
                rect: native_rect(shape.rect),
                radius: shape.radius,
                stroke: if let Command::Stroke { width, .. } = *command {
                    Some(width)
                } else {
                    None
                },
                brush: unsafe { target.CreateSolidColorBrush(&native_color(shape.color), None)? },
            },
            Command::Text {
                rect,
                text,
                size,
                color,
                centered,
            } => {
                // A fixed system family is sufficient for a qualification
                // primitive. DirectWrite owns font selection/fallback.
                let factory = text_factory
                    .as_ref()
                    .ok_or(RasterError::Invalid("missing text factory"))?;
                let format = unsafe {
                    factory.CreateTextFormat(
                        w!("Segoe UI"),
                        None,
                        DWRITE_FONT_WEIGHT_NORMAL,
                        DWRITE_FONT_STYLE_NORMAL,
                        DWRITE_FONT_STRETCH_NORMAL,
                        size,
                        w!("en-US"),
                    )?
                };
                unsafe {
                    format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
                    format.SetTextAlignment(if centered {
                        DWRITE_TEXT_ALIGNMENT_CENTER
                    } else {
                        DWRITE_TEXT_ALIGNMENT_LEADING
                    })?;
                }
                Prepared::Text {
                    rect: native_rect(rect),
                    text: text.encode_utf16().collect(),
                    format,
                    brush: unsafe { target.CreateSolidColorBrush(&native_color(color), None)? },
                }
            }
            Command::Bitmap {
                rect,
                clip,
                image,
                opacity,
            } => {
                let bitmap_properties = D2D1_BITMAP_PROPERTIES {
                    pixelFormat: properties.pixelFormat,
                    dpiX: 96.0,
                    dpiY: 96.0,
                };
                // SAFETY: the bitmap owns exactly stride * height bytes. All
                // dimensions/stride/channel ranges were validated at construction.
                // CreateBitmap copies these bytes before returning.
                let bitmap = unsafe {
                    target.CreateBitmap(
                        D2D_SIZE_U {
                            width: image.width,
                            height: image.height,
                        },
                        Some(image.pixels.as_ptr().cast()),
                        image.stride,
                        &bitmap_properties,
                    )?
                };
                Prepared::Bitmap {
                    rect: native_rect(rect),
                    clip: clip.map(native_rect),
                    bitmap,
                    opacity,
                }
            }
        });
    }
    let clear = native_color(Color {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: 0.0,
    });
    // SAFETY: input is validated and every prepared pointer/resource stays
    // alive; these synchronous calls only target the created WIC surface.
    unsafe {
        // Grayscale suits transparent premultiplied targets (no ClearType).
        target.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        target.BeginDraw();
        target.Clear(Some(&clear));
        for command in &prepared {
            match command {
                Prepared::Shape {
                    rect,
                    radius,
                    stroke,
                    brush,
                } => {
                    if *radius == 0.0 {
                        if let Some(width) = stroke {
                            target.DrawRectangle(rect, brush, *width, None);
                        } else {
                            target.FillRectangle(rect, brush);
                        }
                    } else {
                        let rounded = D2D1_ROUNDED_RECT {
                            rect: *rect,
                            radiusX: *radius,
                            radiusY: *radius,
                        };
                        if let Some(width) = stroke {
                            target.DrawRoundedRectangle(&rounded, brush, *width, None);
                        } else {
                            target.FillRoundedRectangle(&rounded, brush);
                        }
                    }
                }
                Prepared::Text {
                    rect,
                    text,
                    format,
                    brush,
                } => {
                    target.DrawText(
                        text,
                        format,
                        rect,
                        brush,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        DWRITE_MEASURING_MODE_NATURAL,
                    );
                }
                Prepared::Bitmap {
                    rect,
                    clip,
                    bitmap,
                    opacity,
                } => {
                    if let Some(clip) = clip {
                        target.PushAxisAlignedClip(clip, D2D1_ANTIALIAS_MODE_ALIASED);
                    }
                    target.DrawBitmap(
                        bitmap,
                        Some(rect),
                        *opacity,
                        D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                        None,
                    );
                    if clip.is_some() {
                        target.PopAxisAlignedClip();
                    }
                }
            }
        }
        target.EndDraw(None, None)?;
    }
    drop(prepared);
    drop(target);

    // Dimensions above bound the four-byte contiguous row/total to 64 MiB,
    // also safely below the WIC u32 buffer-size/stride limits.
    let stride = width * 4;
    let mut pixels = vec![0u8; (stride * height) as usize];
    // SAFETY: Null WICRect requests the whole bitmap. The initialized buffer
    // is precisely sized for the rows and WIC's premultiplied BGRA format.
    unsafe { bitmap.CopyPixels(std::ptr::null(), stride, &mut pixels)? };
    Ok(Raster {
        width,
        height,
        pixels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn panel(radius: f32, a: f32) -> Shape {
        Shape {
            rect: DipRect {
                left: 4.0,
                top: 4.0,
                right: 28.0,
                bottom: 28.0,
            },
            radius,
            color: Color {
                r: 1.0,
                g: 0.0,
                b: 0.0,
                a,
            },
        }
    }

    fn pixel(raster: &Raster, x: u32, y: u32) -> &[u8] {
        let offset = ((y * raster.width + x) * 4) as usize;
        &raster.pixels[offset..offset + 4]
    }

    #[test]
    fn actual_wic_readback_solid_and_rounded_alpha() {
        let sta = StaApartment::initialize().unwrap();
        let solid = render_shapes(&sta, 32, 32, 96, &[panel(0.0, 0.5)]).unwrap();
        assert_eq!(
            (solid.width, solid.height, solid.pixels.len()),
            (32, 32, 4096)
        );
        let p = pixel(&solid, 16, 16);
        assert_eq!(&p[..2], &[0, 0]); // B/G channels
        assert!((127..=128).contains(&p[2])); // premultiplied red
        assert!((127..=128).contains(&p[3])); // alpha
        assert_eq!(pixel(&solid, 0, 0), &[0, 0, 0, 0]);
        assert_eq!(pixel(&solid, 4, 4), p);
        let rounded = render_shapes(&sta, 32, 32, 96, &[panel(10.0, 0.5)]).unwrap();
        assert_eq!(pixel(&rounded, 4, 4), &[0, 0, 0, 0]);
        assert_eq!(pixel(&rounded, 16, 16), p);
        assert!(rounded
            .pixels
            .chunks_exact(4)
            .any(|p| p[3] > 0 && p[3] < 127)); // AA edge
    }

    #[test]
    fn actual_dpi_and_painter_order() {
        let sta = StaApartment::initialize().unwrap();
        let base = panel(0.0, 1.0);
        let overlay = Shape {
            rect: DipRect {
                left: 10.0,
                top: 10.0,
                right: 16.0,
                bottom: 16.0,
            },
            radius: 0.0,
            color: Color {
                r: 0.0,
                g: 1.0,
                b: 0.0,
                a: 1.0,
            },
        };
        let raster = render_shapes(&sta, 48, 48, 144, &[base, overlay]).unwrap();
        assert_eq!(pixel(&raster, 5, 5), &[0, 0, 0, 0]);
        assert_eq!(pixel(&raster, 6, 6), &[0, 0, 255, 255]);
        assert_eq!(pixel(&raster, 16, 16), &[0, 255, 0, 255]);
        let blank = render_shapes(&sta, 48, 48, 144, &[]).unwrap();
        assert!(blank.pixels.iter().all(|v| *v == 0));
    }

    #[test]
    fn rejects_invalid_and_oversized_input() {
        let sta = StaApartment::initialize().unwrap();
        assert!(matches!(
            render_shapes(&sta, 4097, 32, 96, &[]),
            Err(RasterError::Invalid(_))
        ));
        assert!(matches!(
            render_shapes(&sta, 32, 32, 96, &[panel(f32::NAN, 1.0)]),
            Err(RasterError::Invalid(_))
        ));
        assert!(matches!(
            render_shapes(&sta, 32, 32, 96, &[panel(13.0, 1.0)]),
            Err(RasterError::Invalid(_))
        ));
        assert!(matches!(
            render_shapes(&sta, 32, 32, 96, &[panel(0.0, 1.1)]),
            Err(RasterError::Invalid(_))
        ));
    }

    #[test]
    fn actual_text_bitmap_clip_alpha_and_stroke() {
        let sta = StaApartment::initialize().unwrap();
        let image = BgraBitmap::new(1, 1, 8, vec![0, 100, 0, 128, 77, 77, 77, 77]).unwrap();
        let rect = |left, top, right, bottom| DipRect {
            left,
            top,
            right,
            bottom,
        };
        let raster = render_commands(
            &sta,
            96,
            64,
            96,
            &[
                Command::Bitmap {
                    rect: rect(4.0, 4.0, 28.0, 28.0),
                    clip: Some(rect(8.0, 8.0, 24.0, 24.0)),
                    image: &image,
                    opacity: 0.5,
                },
                Command::Text {
                    rect: rect(32.0, 4.0, 88.0, 28.0),
                    text: "Hello \u{00e9}",
                    size: 18.0,
                    color: Color {
                        r: 1.0,
                        g: 1.0,
                        b: 1.0,
                        a: 1.0,
                    },
                    centered: false,
                },
                Command::Stroke {
                    shape: Shape {
                        rect: rect(4.5, 32.5, 28.5, 56.5),
                        radius: 5.0,
                        color: Color {
                            r: 1.0,
                            g: 0.0,
                            b: 0.0,
                            a: 1.0,
                        },
                    },
                    width: 1.0,
                },
                // Draw after clip; confirms clip was popped and order retained.
                Command::Shape(Shape {
                    rect: rect(32.0, 32.0, 48.0, 48.0),
                    radius: 0.0,
                    color: Color {
                        r: 0.0,
                        g: 0.0,
                        b: 1.0,
                        a: 1.0,
                    },
                }),
            ],
        )
        .unwrap();
        assert_eq!(pixel(&raster, 6, 6), &[0, 0, 0, 0]);
        let icon = pixel(&raster, 16, 16);
        assert_eq!(icon[0], 0);
        assert!((49..=51).contains(&icon[1]));
        assert_eq!(icon[2], 0);
        assert!((63..=65).contains(&icon[3]));
        assert_eq!(pixel(&raster, 26, 26), &[0, 0, 0, 0]);
        let glyph_pixels = (4..28)
            .flat_map(|y| (32..88).map(move |x| (x, y)))
            .filter(|&(x, y)| pixel(&raster, x, y)[3] != 0)
            .count();
        assert!(glyph_pixels > 20);
        for y in 0..31 {
            for x in 88..96 {
                assert_eq!(pixel(&raster, x, y), &[0, 0, 0, 0]);
            }
        }
        assert_eq!(pixel(&raster, 16, 32), &[0, 0, 255, 255]);
        assert_eq!(pixel(&raster, 16, 44), &[0, 0, 0, 0]);
        assert_eq!(pixel(&raster, 40, 40), &[255, 0, 0, 255]);
    }

    #[test]
    fn invalid_bgra_utf16_clip_and_stroke_are_rejected() {
        let sta = StaApartment::initialize().unwrap();
        assert!(BgraBitmap::new(1, 1, 3, vec![0; 3]).is_err());
        assert!(BgraBitmap::new(1, 1, 4, vec![0, 255, 0, 1]).is_err());
        assert!(BgraBitmap::new(513, 1, 513 * 4, vec![0; 513 * 4]).is_err());
        let long = "\u{1f600}".repeat(513);
        let text = Command::Text {
            rect: panel(0.0, 1.0).rect,
            text: &long,
            size: 12.0,
            color: panel(0.0, 1.0).color,
            centered: true,
        };
        assert!(matches!(
            render_commands(&sta, 32, 32, 96, &[text]),
            Err(RasterError::Invalid(_))
        ));
        let image = BgraBitmap::new(1, 1, 4, vec![0, 0, 0, 0]).unwrap();
        let bad = Command::Bitmap {
            rect: panel(0.0, 1.0).rect,
            clip: Some(DipRect {
                left: 0.0,
                top: 0.0,
                right: 33.0,
                bottom: 32.0,
            }),
            image: &image,
            opacity: 1.0,
        };
        assert!(matches!(
            render_commands(&sta, 32, 32, 96, &[bad]),
            Err(RasterError::Invalid(_))
        ));
        let stroke = Command::Stroke {
            shape: panel(0.0, 1.0),
            width: f32::NAN,
        };
        assert!(matches!(
            render_commands(&sta, 32, 32, 96, &[stroke]),
            Err(RasterError::Invalid(_))
        ));
    }
}
