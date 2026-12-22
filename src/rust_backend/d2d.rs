// SPDX-License-Identifier: GPL-3.0-or-later
//! Experimental offscreen Direct2D software shapes with WIC PBGRA readback.
//! No window, presentation, GPU device, or compositor is created. This is a
//! rendering qualification primitive, not the live Dock renderer.

use super::{paint::DipRect, window::StaApartment};
use std::fmt;
use windows::Win32::{
    Graphics::{
        Direct2D::{
            Common::{D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_RECT_F},
            D2D1CreateFactory, ID2D1Factory, D2D1_FACTORY_TYPE_SINGLE_THREADED,
            D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_SOFTWARE, D2D1_ROUNDED_RECT,
        },
        Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
        Imaging::{
            CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory,
            WICBitmapCacheOnLoad,
        },
    },
    System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER},
};

const MAX_EDGE: u32 = 4096;
const MAX_SHAPES: usize = 1024;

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

/// Render a sequence of filled shapes in painter's order on a transparent
/// software target, then return owned pixel data. The borrowed STA proves COM
/// remains initialized on this thread throughout native object creation/teardown.
/// Rectangles must be within the bounded surface's logical extent.
pub fn render_shapes(
    _apartment: &StaApartment,
    width: u32,
    height: u32,
    dpi: u32,
    shapes: &[Shape],
) -> Result<Raster, RasterError> {
    if width == 0 || height == 0 || width > MAX_EDGE || height > MAX_EDGE {
        return Err(RasterError::Invalid("invalid offscreen dimensions"));
    }
    if !(48..=768).contains(&dpi) || shapes.len() > MAX_SHAPES {
        return Err(RasterError::Invalid("invalid DPI or shape count"));
    }
    let scale = dpi as f32 / 96.0;
    let logical_width = width as f32 / scale;
    let logical_height = height as f32 / scale;
    for shape in shapes {
        let r = shape.rect;
        let Color { r: red, g, b, a } = shape.color;
        if ![r.left, r.top, r.right, r.bottom, shape.radius, red, g, b, a]
            .iter()
            .all(|v| v.is_finite())
            || r.left < 0.0
            || r.top < 0.0
            || r.right <= r.left
            || r.bottom <= r.top
            || r.right > logical_width
            || r.bottom > logical_height
            || !(0.0..=(r.bottom - r.top).min(r.right - r.left) / 2.0).contains(&shape.radius)
            || ![red, g, b, a].iter().all(|v| (0.0..=1.0).contains(v))
        {
            return Err(RasterError::Invalid("invalid shape geometry or color"));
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

    // Create fallible resources before BeginDraw so every begun draw reaches
    // EndDraw. It reports deferred errors (e.g. D2DERR_RECREATE_TARGET); no
    // partial output can be returned from this fresh-target-per-call primitive.
    let brushes = shapes
        .iter()
        .map(|shape| {
            let color = D2D1_COLOR_F {
                r: shape.color.r,
                g: shape.color.g,
                b: shape.color.b,
                a: shape.color.a,
            };
            // SAFETY: color is a local initialized value; brushes share the target.
            unsafe { target.CreateSolidColorBrush(&color, None) }
        })
        .collect::<windows::core::Result<Vec<_>>>()?;
    let clear = D2D1_COLOR_F {
        r: 0.0,
        g: 0.0,
        b: 0.0,
        a: 0.0,
    };
    // SAFETY: BeginDraw and EndDraw are paired with no fallible early exits.
    // Every shape's rectangle and radius were checked and pointers live through
    // synchronous calls; all brushes were created on this exact render target.
    unsafe {
        target.BeginDraw();
        target.Clear(Some(&clear));
        for (shape, brush) in shapes.iter().zip(&brushes) {
            let rect = D2D_RECT_F {
                left: shape.rect.left,
                top: shape.rect.top,
                right: shape.rect.right,
                bottom: shape.rect.bottom,
            };
            if shape.radius == 0.0 {
                target.FillRectangle(&rect, brush);
            } else {
                let rounded = D2D1_ROUNDED_RECT {
                    rect,
                    radiusX: shape.radius,
                    radiusY: shape.radius,
                };
                target.FillRoundedRectangle(&rounded, brush);
            }
        }
        target.EndDraw(None, None)?;
    }
    drop(brushes);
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
}
