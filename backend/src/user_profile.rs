//! Translation of `DL.Runtime.UserProfile` and its codec and SQLite boundaries.

use anyhow::{Context, Result, bail, ensure};
use image::{
    DynamicImage, ExtendedColorType, GenericImageView, ImageDecoder, ImageEncoder, ImageFormat,
    Limits,
    codecs::{jpeg::JpegDecoder, png::PngDecoder, png::PngEncoder},
    imageops::{self, FilterType},
};
use rusqlite::{Connection, OptionalExtension, params};
use std::{
    io::{BufRead, Seek},
    sync::Arc,
};

const MAX_NAME_CHARS: usize = 40;
const AVATAR_SIDE: u32 = 256;
const MAX_PNG_BYTES: usize = 512 * 1024;

/// Application-local display data, not an account or a session identity.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UserProfile {
    pub display_name: Option<String>,
    /// Uploaded images in the read model are static, normalized 256 × 256 PNGs.
    pub avatar: Option<ProfileAvatar<Arc<[u8]>>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AvatarPreset {
    Orbit,
    Arc,
    Kite,
    Bloom,
}

impl AvatarPreset {
    fn tag(self) -> &'static str {
        match self {
            Self::Orbit => "orbit",
            Self::Arc => "arc",
            Self::Kite => "kite",
            Self::Bloom => "bloom",
        }
    }

    fn from_tag(tag: &str) -> Option<Self> {
        match tag {
            "orbit" => Some(Self::Orbit),
            "arc" => Some(Self::Arc),
            "kite" => Some(Self::Kite),
            "bloom" => Some(Self::Bloom),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProfileAvatar<T> {
    Image(T),
    Preset(AvatarPreset),
}

/// A normalized avatar, prepared independently of the profile store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedAvatar(Arc<[u8]>);

impl PreparedAvatar {
    /// Center-crops and resizes a static PNG or JPEG without retaining source metadata.
    /// The reader must be positioned at the start of the image.
    pub fn decode(input: impl BufRead + Seek) -> Result<Self> {
        normalize_avatar(input).map(Self)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProfileChange<T> {
    #[default]
    Keep,
    Clear,
    Set(T),
}

/// A patch commits as one unit. [`ProfileChange::Clear`] returns a field to unset.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UserProfileUpdate<'a> {
    pub display_name: ProfileChange<&'a str>,
    pub avatar: ProfileChange<ProfileAvatar<PreparedAvatar>>,
}

impl UserProfile {
    pub(crate) fn apply(&self, patch: UserProfileUpdate<'_>) -> Result<Self> {
        Ok(Self {
            display_name: apply_field(&self.display_name, patch.display_name, normalize_name)?,
            avatar: apply_field(&self.avatar, patch.avatar, |avatar| match avatar {
                ProfileAvatar::Image(prepared) => Ok(ProfileAvatar::Image(prepared.0)),
                ProfileAvatar::Preset(preset) => Ok(ProfileAvatar::Preset(preset)),
            })?,
        })
    }
}

fn apply_field<T: Clone, U>(
    old: &Option<T>,
    change: ProfileChange<U>,
    prepare: impl FnOnce(U) -> Result<T>,
) -> Result<Option<T>> {
    match change {
        ProfileChange::Keep => Ok(old.clone()),
        ProfileChange::Clear => Ok(None),
        ProfileChange::Set(raw) => prepare(raw).map(Some),
    }
}

fn normalize_name(raw: &str) -> Result<String> {
    ensure!(
        !raw.chars()
            .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')),
        "The display name must not contain line breaks or control characters"
    );
    let name = raw.trim();
    ensure!(
        !name.is_empty() && name.chars().count() <= MAX_NAME_CHARS,
        "The display name must contain 1 to {MAX_NAME_CHARS} Unicode characters after trimming"
    );
    Ok(name.to_owned())
}

fn normalize_avatar(input: impl BufRead + Seek) -> Result<Arc<[u8]>> {
    let decoded = decode_avatar(input)?;
    let (w, h) = decoded.dimensions();
    let side = w.min(h);
    let png = render_crop(&decoded, (w - side) / 2, (h - side) / 2, side, AVATAR_SIDE)?;
    ensure!(
        !png.is_empty() && png.len() <= MAX_PNG_BYTES,
        "The normalized avatar PNG has an invalid size"
    );
    Ok(png.into())
}

fn decode_avatar(mut input: impl BufRead + Seek) -> Result<DynamicImage> {
    let mut signature = [0; 8];
    let start = input.stream_position()?;
    input
        .read_exact(&mut signature)
        .context("Could not read the avatar image signature")?;
    input.seek(std::io::SeekFrom::Start(start))?;
    match image::guess_format(&signature) {
        Ok(ImageFormat::Png) => {
            let decoder =
                PngDecoder::with_limits(input, Limits::default()).context("Invalid PNG avatar")?;
            ensure!(!decoder.is_apng()?, "Animated avatars are not supported");
            decode(decoder)
        }
        Ok(ImageFormat::Jpeg) => decode(JpegDecoder::new(input).context("Invalid JPEG avatar")?),
        _ => bail!("The avatar must be a static PNG or JPEG image"),
    }
}

fn decode(decoder: impl ImageDecoder) -> Result<DynamicImage> {
    let (w, h) = decoder.dimensions();
    ensure!(w > 0 && h > 0, "The avatar image has empty dimensions");
    // Image decoders do not all enforce the library's allocation budget on the decoded buffer.
    Limits::default()
        .reserve(decoder.total_bytes())
        .context("Not enough memory to decode the avatar image")?;
    DynamicImage::from_decoder(decoder).context("Failed to decode the avatar image")
}

fn render_crop(image: &DynamicImage, x: u32, y: u32, side: u32, target: u32) -> Result<Vec<u8>> {
    let crop = image.view(x, y, side, side);
    let pixels = imageops::resize(&*crop, target, target, FilterType::Lanczos3);
    let mut png = Vec::new();
    PngEncoder::new(&mut png)
        .write_image(&pixels, target, target, ExtendedColorType::Rgba8)
        .context("Failed to encode the avatar as PNG")?;
    Ok(png)
}

const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS user_profile(
        singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
        display_name TEXT CHECK(length(display_name) BETWEEN 1 AND 40),
        avatar_png BLOB CHECK(length(avatar_png) BETWEEN 1 AND 524288),
        avatar_preset TEXT CHECK(avatar_preset IS NULL OR
            (avatar_png IS NULL AND avatar_preset IN ('orbit', 'arc', 'kite', 'bloom')))
    ) STRICT;";

pub(crate) fn init(db: &Connection) -> Result<()> {
    db.execute_batch(SCHEMA)?;
    let has_preset: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('user_profile') WHERE name = 'avatar_preset')",
        [], |row| row.get(0),
    )?;
    if !has_preset {
        db.execute_batch(
            "ALTER TABLE user_profile ADD COLUMN avatar_preset TEXT
            CHECK(avatar_preset IS NULL OR
                (avatar_png IS NULL AND avatar_preset IN ('orbit', 'arc', 'kite', 'bloom')));",
        )?;
    }
    Ok(())
}

pub(crate) fn load(db: &Connection, disk: bool) -> Result<UserProfile> {
    if !disk {
        return Ok(UserProfile::default());
    }
    let row = db
        .query_row(
            "SELECT display_name, avatar_png, avatar_preset FROM user_profile WHERE singleton = 1",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get::<_, Option<Vec<u8>>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()
        .context("Failed to read the user profile")?;
    let Some((display_name, png, tag)) = row else {
        return Ok(UserProfile::default());
    };
    let avatar = match (png, tag) {
        (png, None) => png.map(|png| ProfileAvatar::Image(png.into())),
        (None, Some(tag)) => Some(ProfileAvatar::Preset(
            AvatarPreset::from_tag(&tag).context("Unknown avatar preset")?,
        )),
        (Some(_), Some(_)) => {
            bail!("A stored profile cannot contain both an avatar image and a preset")
        }
    };
    Ok(UserProfile {
        display_name,
        avatar,
    })
}

pub(crate) fn commit(db: &mut Connection, next: &UserProfile) -> Result<()> {
    let (png, tag) = match next.avatar.as_ref() {
        None => (None, None),
        Some(ProfileAvatar::Image(png)) => (Some(png.as_ref()), None),
        Some(ProfileAvatar::Preset(preset)) => (None, Some(preset.tag())),
    };
    let tx = db.transaction()?;
    tx.execute(
        "INSERT INTO user_profile (singleton, display_name, avatar_png, avatar_preset) VALUES (1, ?1, ?2, ?3)
         ON CONFLICT(singleton) DO UPDATE SET
            display_name = excluded.display_name,
            avatar_png = excluded.avatar_png,
            avatar_preset = excluded.avatar_preset",
        params![next.display_name.as_deref(), png, tag],
    )?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, RgbImage, codecs::jpeg::JpegEncoder};
    use std::io::Cursor;

    // CodecContract.rendered: run the actual PNG/JPEG decode, resample and PNG encode
    // adapters. Wrong visible pixels, carried EXIF or a non-static PNG falsify the premise.
    #[test]
    fn image_codecs_render_pixels_without_carrying_exif() -> Result<()> {
        let pixels = RgbImage::from_fn(96, 32, |x, _| {
            if (32..64).contains(&x) {
                Rgb([10, 220, 40])
            } else {
                Rgb([230, 20, 40])
            }
        });
        // Little-endian TIFF metadata with an orientation entry (no transform).
        let exif = b"II\x2a\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x01\0\0\0\0\0\0\0";
        let mut png = Vec::new();
        let mut png_encoder = PngEncoder::new(&mut png);
        png_encoder.set_exif_metadata(exif.to_vec())?;
        png_encoder.write_image(&pixels, 96, 32, ExtendedColorType::Rgb8)?;
        let mut jpeg = Vec::new();
        let mut jpeg_encoder = JpegEncoder::new(&mut jpeg);
        jpeg_encoder.set_exif_metadata(exif.to_vec())?;
        jpeg_encoder.encode_image(&pixels)?;
        assert_eq!(
            PngDecoder::new(Cursor::new(&png))?
                .exif_metadata()?
                .as_deref(),
            Some(exif.as_slice())
        );
        assert_eq!(
            JpegDecoder::new(Cursor::new(&jpeg))?
                .exif_metadata()?
                .as_deref(),
            Some(exif.as_slice())
        );

        for source in [png, jpeg] {
            let decoded = decode_avatar(Cursor::new(&source))?;
            let avatar = render_crop(&decoded, 40, 5, 16, 56)?;
            let mut decoder = PngDecoder::new(Cursor::new(avatar))?;
            assert_eq!(decoder.dimensions(), (56, 56));
            assert!(!decoder.is_apng()?);
            assert!(decoder.exif_metadata()?.is_none());
            let image = DynamicImage::from_decoder(decoder)?;
            for x in [2, 27, 53] {
                let [r, g, b, a] = image.get_pixel(x, 28).0;
                assert!(r < 50 && g > 180 && b < 80 && a == 255);
            }
        }
        Ok(())
    }

    // CodecContract.rendered: observe the actual decoder and resampler on a
    // large, uncompressed PNG. Wrong output dimensions or crop pixels would
    // falsify the pixel-result premise for this successful encode.
    #[test]
    fn png_codec_resamples_a_large_source() -> Result<()> {
        use image::codecs::png::{CompressionType, FilterType};
        let (width, height) = (5000, 800);
        let source = RgbImage::from_fn(width, height, |x, _| {
            if (2100..2900).contains(&x) {
                Rgb([40, 180, 110])
            } else {
                Rgb([210, 40, 30])
            }
        });
        let mut png = Vec::new();
        PngEncoder::new_with_quality(
            &mut png,
            CompressionType::Uncompressed,
            FilterType::NoFilter,
        )
        .write_image(&source, width, height, ExtendedColorType::Rgb8)?;
        assert!(png.len() > 10 * 1024 * 1024);
        let prepared = PreparedAvatar::decode(Cursor::new(png))?;
        let pixels = DynamicImage::from_decoder(PngDecoder::new(Cursor::new(prepared.0))?)?;
        assert_eq!(pixels.dimensions(), (256, 256));
        for point in [(0, 0), (128, 128), (255, 255)] {
            assert_eq!(pixels.get_pixel(point.0, point.1).0, [40, 180, 110, 255]);
        }
        Ok(())
    }
}
