use fast_image_resize::{PixelType, Resizer, images::Image};
use moxcms::{ColorProfile, Layout, TransformOptions};
use png::{BitDepth, ColorType, Decoder, Encoder, Limits, Transformations};
use std::io::Cursor;

const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_PIXELS: u32 = 4_194_304;
const MAX_DIMENSION: u32 = 4096;
const MAX_PROFILE_BYTES: usize = 1024 * 1024;
const MAX_REGIONS: usize = 64;

#[repr(u32)]
#[derive(Debug)]
pub enum CodecError {
    Invalid = 1,
    Limit = 2,
    Processing = 3,
}

#[derive(Clone, Copy)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Region {
    pub fn fits(self, width: u32, height: u32) -> bool {
        self.width > 0
            && self.height > 0
            && self.x <= width
            && self.y <= height
            && self.width <= width - self.x
            && self.height <= height - self.y
    }
}

pub enum Transform<'a> {
    Mask(&'a [Region]),
    View {
        region: Region,
        width: u32,
        height: u32,
    },
}

pub fn transform_png(
    input: &[u8],
    width: u32,
    height: u32,
    transform: Transform<'_>,
) -> Result<Vec<u8>, CodecError> {
    apply_transform(decode(input, width, height)?, transform)
}

struct Raster {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    alpha: bool,
}

impl Raster {
    fn pixel_type(&self) -> PixelType {
        if self.alpha {
            PixelType::U8x4
        } else {
            PixelType::U8x3
        }
    }

    fn channels(&self) -> usize {
        self.pixel_type().size()
    }

    fn mask(&mut self, region: Region) -> Result<(), CodecError> {
        if !region.fits(self.width, self.height) {
            return Err(CodecError::Invalid);
        }
        let channels = self.channels();
        let stride = self.width as usize * channels;
        for row in self
            .pixels
            .chunks_exact_mut(stride)
            .skip(region.y as usize)
            .take(region.height as usize)
        {
            let start = region.x as usize * channels;
            let end = start + region.width as usize * channels;
            for pixel in row[start..end].chunks_exact_mut(channels) {
                pixel[..3].fill(0);
                if self.alpha {
                    pixel[3] = 255;
                }
            }
        }
        Ok(())
    }

    fn view(mut self, region: Region, width: u32, height: u32) -> Result<Self, CodecError> {
        if !region.fits(self.width, self.height)
            || width == 0
            || width > region.width
            || height == 0
            || height > region.height
        {
            return Err(CodecError::Invalid);
        }
        let channels = self.channels();
        if region.width != self.width || region.height != self.height {
            let start = region.x as usize * channels;
            let end = start + region.width as usize * channels;
            let stride = self.width as usize * channels;
            let mut pixels =
                Vec::with_capacity(region.width as usize * region.height as usize * channels);
            for row in self
                .pixels
                .chunks_exact(stride)
                .skip(region.y as usize)
                .take(region.height as usize)
            {
                pixels.extend_from_slice(&row[start..end]);
            }
            self.pixels = pixels;
            self.width = region.width;
            self.height = region.height;
        }
        if width != self.width || height != self.height {
            let pixel_type = self.pixel_type();
            let source = Image::from_vec_u8(self.width, self.height, self.pixels, pixel_type)
                .map_err(|_| CodecError::Processing)?;
            let mut output = Image::new(width, height, pixel_type);
            Resizer::new()
                .resize(&source, &mut output, None)
                .map_err(|_| CodecError::Processing)?;
            self.pixels = output.into_vec();
            self.width = width;
            self.height = height;
        }
        Ok(self)
    }
}

fn decode(input: &[u8], width: u32, height: u32) -> Result<Raster, CodecError> {
    if input.len() > MAX_BYTES {
        return Err(CodecError::Limit);
    }
    let mut decoder = Decoder::new_with_limits(
        Cursor::new(input),
        Limits {
            bytes: 32 * 1024 * 1024,
        },
    );
    decoder.set_ignore_text_chunk(true);
    decoder.set_transformations(Transformations::normalize_to_color8());
    let header = decoder
        .read_header_info()
        .map_err(|_| CodecError::Invalid)?;
    if header.width > MAX_DIMENSION
        || header.height > MAX_DIMENSION
        || header.width * header.height > MAX_PIXELS
    {
        return Err(CodecError::Limit);
    }
    if header.width != width || header.height != height {
        return Err(CodecError::Invalid);
    }
    let mut reader = decoder.read_info().map_err(|_| CodecError::Invalid)?;
    let mut pixels = vec![0; reader.output_buffer_size().ok_or(CodecError::Limit)?];
    let frame = reader
        .next_frame(&mut pixels)
        .map_err(|_| CodecError::Invalid)?;
    if frame.width != width || frame.height != height || frame.bit_depth != BitDepth::Eight {
        return Err(CodecError::Invalid);
    }
    reader.finish().map_err(|_| CodecError::Invalid)?;
    let alpha = match frame.color_type {
        ColorType::Rgba | ColorType::GrayscaleAlpha => true,
        ColorType::Rgb | ColorType::Grayscale => false,
        ColorType::Indexed => return Err(CodecError::Invalid),
    };
    pixels.truncate(frame.buffer_size());
    if let Some(profile) = &reader.info().icc_profile {
        if profile.len() > MAX_PROFILE_BYTES {
            return Err(CodecError::Limit);
        }
        let source = ColorProfile::new_from_slice(profile).map_err(|_| CodecError::Invalid)?;
        let layout = match frame.color_type {
            ColorType::Rgb => Layout::Rgb,
            ColorType::Rgba => Layout::Rgba,
            ColorType::Grayscale => Layout::Gray,
            ColorType::GrayscaleAlpha => Layout::GrayAlpha,
            ColorType::Indexed => return Err(CodecError::Invalid),
        };
        let destination = if alpha { Layout::Rgba } else { Layout::Rgb };
        let transform = source
            .create_transform_8bit(
                layout,
                &ColorProfile::new_srgb(),
                destination,
                TransformOptions::default(),
            )
            .map_err(|_| CodecError::Invalid)?;
        let mut converted = vec![0; width as usize * height as usize * (3 + usize::from(alpha))];
        transform
            .transform(&pixels, &mut converted)
            .map_err(|_| CodecError::Invalid)?;
        pixels = converted;
    } else if matches!(
        frame.color_type,
        ColorType::Grayscale | ColorType::GrayscaleAlpha
    ) {
        let mut expanded =
            Vec::with_capacity(width as usize * height as usize * (3 + usize::from(alpha)));
        for sample in pixels.chunks_exact(1 + usize::from(alpha)) {
            expanded.extend_from_slice(&[sample[0]; 3]);
            if alpha {
                expanded.push(sample[1]);
            }
        }
        pixels = expanded;
    }
    Ok(Raster {
        width,
        height,
        pixels,
        alpha,
    })
}

fn encode(image: Raster) -> Result<Vec<u8>, CodecError> {
    let mut output = Vec::new();
    let mut encoder = Encoder::new(&mut output, image.width, image.height);
    encoder.set_color(if image.alpha {
        ColorType::Rgba
    } else {
        ColorType::Rgb
    });
    let mut writer = encoder.write_header().map_err(|_| CodecError::Processing)?;
    writer
        .write_image_data(&image.pixels)
        .map_err(|_| CodecError::Processing)?;
    writer.finish().map_err(|_| CodecError::Processing)?;
    if output.len() > MAX_BYTES {
        return Err(CodecError::Limit);
    }
    Ok(output)
}

fn apply_transform(mut image: Raster, transform: Transform<'_>) -> Result<Vec<u8>, CodecError> {
    match transform {
        Transform::Mask(regions) => {
            if regions.len() > MAX_REGIONS {
                return Err(CodecError::Limit);
            }
            for &region in regions {
                image.mask(region)?;
            }
        }
        Transform::View {
            region,
            width,
            height,
        } => image = image.view(region, width, height)?,
    }
    encode(image)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_mask_and_crop_reuse_the_png_codec() {
        let original = encode(Raster {
            width: 3,
            height: 2,
            pixels: [0x60, 0x70, 0x80].repeat(6),
            alpha: false,
        })
        .unwrap();
        let mask = Region {
            x: 1,
            y: 1,
            width: 1,
            height: 1,
        };
        let protected = transform_png(&original, 3, 2, Transform::Mask(&[mask])).unwrap();
        let crop = transform_png(
            &protected,
            3,
            2,
            Transform::View {
                region: mask,
                width: 1,
                height: 1,
            },
        )
        .unwrap();
        assert_eq!(decode(&crop, 1, 1).unwrap().pixels, [0, 0, 0]);
        assert!(matches!(
            transform_png(&original, 2, 2, Transform::Mask(&[])),
            Err(CodecError::Invalid)
        ));
        let outside = Region { x: 3, ..mask };
        assert!(matches!(
            transform_png(&original, 3, 2, Transform::Mask(&[outside])),
            Err(CodecError::Invalid)
        ));
    }

    // Replaces visual-store.test.ts: "wide-gamut images are normalized to sRGB
    // before the ICC profile is dropped" and "source metadata is copied before
    // decode, monochrome transparent images are valid".
    fn png_with(
        color: ColorType,
        width: u32,
        height: u32,
        pixels: &[u8],
        profile: Option<&[u8]>,
    ) -> Vec<u8> {
        let mut info = png::Info::with_size(width, height);
        info.color_type = color;
        info.bit_depth = BitDepth::Eight;
        info.icc_profile = profile.map(std::borrow::Cow::Borrowed);
        let mut output = Vec::new();
        let mut writer = Encoder::with_info(&mut output, info)
            .unwrap()
            .write_header()
            .unwrap();
        writer.write_image_data(pixels).unwrap();
        writer.finish().unwrap();
        output
    }

    fn has_profile(png: &[u8]) -> bool {
        let decoder = Decoder::new(Cursor::new(png));
        decoder.read_info().unwrap().info().icc_profile.is_some()
    }

    #[test]
    fn wide_gamut_pixels_are_converted_to_srgb_before_the_profile_is_dropped() {
        let pixel = [200, 100, 50];
        let p3 = ColorProfile::new_display_p3().encode().unwrap();
        let wide = png_with(ColorType::Rgb, 1, 1, &pixel, Some(&p3));
        assert!(has_profile(&wide));
        let normalized = transform_png(&wide, 1, 1, Transform::Mask(&[])).unwrap();
        assert!(
            !has_profile(&normalized),
            "the output must not carry the source profile"
        );
        let converted = decode(&normalized, 1, 1).unwrap();
        assert!(!converted.alpha);
        // The same code values in the wider P3 gamut are more saturated in sRGB.
        assert_ne!(converted.pixels, pixel);
        assert!(converted.pixels[0] >= pixel[0], "{:?}", converted.pixels);
        assert!(converted.pixels[1] <= pixel[1], "{:?}", converted.pixels);
        assert!(converted.pixels[2] <= pixel[2], "{:?}", converted.pixels);

        // An sRGB profile leaves the pixels alone (within rounding) and is dropped too.
        let srgb = ColorProfile::new_srgb().encode().unwrap();
        let plain = png_with(ColorType::Rgb, 1, 1, &pixel, Some(&srgb));
        let same = transform_png(&plain, 1, 1, Transform::Mask(&[])).unwrap();
        assert!(!has_profile(&same));
        for (got, want) in decode(&same, 1, 1).unwrap().pixels.iter().zip(pixel) {
            assert!(got.abs_diff(want) <= 1, "{got} vs {want}");
        }

        // Alpha survives the conversion untouched.
        let with_alpha = png_with(ColorType::Rgba, 1, 1, &[200, 100, 50, 77], Some(&p3));
        let output = transform_png(&with_alpha, 1, 1, Transform::Mask(&[])).unwrap();
        let converted = decode(&output, 1, 1).unwrap();
        assert!(converted.alpha);
        assert_eq!(converted.pixels[3], 77);

        // A profile that cannot be parsed is an invalid image, not a pass-through.
        let broken = png_with(
            ColorType::Rgb,
            1,
            1,
            &pixel,
            Some(b"this is not an ICC profile"),
        );
        assert!(matches!(
            transform_png(&broken, 1, 1, Transform::Mask(&[])),
            Err(CodecError::Invalid)
        ));
    }

    #[test]
    fn monochrome_and_fully_transparent_images_are_valid_and_keep_their_pixels() {
        let gray = png_with(ColorType::Grayscale, 2, 1, &[10, 200], None);
        let output = transform_png(&gray, 2, 1, Transform::Mask(&[])).unwrap();
        let image = decode(&output, 2, 1).unwrap();
        assert!(!image.alpha);
        assert_eq!(image.pixels, [10, 10, 10, 200, 200, 200]);
        let gray_alpha = png_with(ColorType::GrayscaleAlpha, 1, 1, &[90, 0], None);
        let image = decode(&gray_alpha, 1, 1).unwrap();
        assert!(image.alpha);
        assert_eq!(image.pixels, [90, 90, 90, 0]);
        // A single-colour, fully transparent image is an ordinary image.
        let clear = png_with(ColorType::Rgba, 2, 2, &[0; 16], None);
        let output = transform_png(&clear, 2, 2, Transform::Mask(&[])).unwrap();
        assert_eq!(decode(&output, 2, 2).unwrap().pixels, [0; 16]);
        // Masking makes covered pixels opaque black.
        let region = Region {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        let output = transform_png(&clear, 2, 2, Transform::Mask(&[region])).unwrap();
        let masked = decode(&output, 2, 2).unwrap();
        assert_eq!(&masked.pixels[..4], [0, 0, 0, 255]);
        assert_eq!(&masked.pixels[4..], [0; 12]);
    }
}
