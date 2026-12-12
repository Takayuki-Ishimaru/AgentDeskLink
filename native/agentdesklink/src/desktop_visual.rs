use crate::visual_store::{
    CoordinateSpace, Crop, DesktopCoordinateSpace, DesktopTransform, ProtectedImage, Redaction,
    RedactionMethod, RedactionScope, Viewport,
};
use adl_visual_codec::{CodecError, Region, Transform, transform_png};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::Deserialize;

const MAX_PNG_BYTES: usize = 8 * 1024 * 1024;
const MAX_MASKS: usize = 64;
const MAX_SOURCE_DIMENSION: u32 = 4096;
const MAX_SOURCE_PIXELS: u32 = 4_194_304;

#[derive(Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub struct VisualPermission {
    pub enabled: bool,
    pub allow_unredacted: bool,
    mask_regions: Vec<Crop>,
}

impl VisualPermission {
    pub(crate) fn new(enabled: bool, allow_unredacted: bool, mask_regions: Vec<Crop>) -> Self {
        Self { enabled, allow_unredacted, mask_regions }
    }

    pub fn from_grant(enabled: bool) -> Self {
        Self {
            enabled,
            allow_unredacted: enabled,
            ..Self::default()
        }
    }

    pub fn valid(&self) -> bool {
        self.mask_regions.len() <= MAX_MASKS
            && self
                .mask_regions
                .iter()
                .all(|mask| region(mask).fits(MAX_SOURCE_DIMENSION, MAX_SOURCE_DIMENSION))
    }
}

fn region(crop: &Crop) -> Region {
    Region {
        x: crop.x,
        y: crop.y,
        width: crop.width,
        height: crop.height,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WireCapture {
    png_base64: String,
    captured_at: String,
    coordinate_space: CoordinateSpace,
    viewport: Viewport,
    source_to_desktop: DesktopTransform,
    surface_epoch: String,
    #[serde(default, deserialize_with = "present_input_token")]
    input_token: Option<String>,
    redacted: bool,
}

impl WireCapture {
    pub fn has_input_token(&self) -> bool {
        self.input_token.is_some()
    }

    pub fn matches_epoch(&self, epoch: &str) -> bool {
        self.surface_epoch == epoch
    }

    pub fn protect(self, permission: &VisualPermission) -> Result<ProtectedImage, &'static str> {
        if !permission.enabled || (cfg!(target_os = "macos") && !permission.allow_unredacted) {
            return Err("E_PRIVACY_BLOCKED");
        }
        let space = if cfg!(target_os = "macos") {
            DesktopCoordinateSpace::DesktopPointsTopLeft
        } else {
            DesktopCoordinateSpace::DesktopPhysicalPixels
        };
        let bounds = &self.viewport;
        let transform = &self.source_to_desktop;
        if self.coordinate_space != CoordinateSpace::WindowPixels
            || transform.coordinate_space != space
            || !transform.origin_x.is_finite()
            || !transform.origin_y.is_finite()
            || !positive(transform.scale_x)
            || !positive(transform.scale_y)
            || !positive(bounds.device_scale_factor)
            || bounds.scroll_x != 0.0
            || bounds.scroll_y != 0.0
            || self.captured_at.len() > 64
            || chrono::DateTime::parse_from_rfc3339(&self.captured_at).is_err()
            || !valid_surface_epoch(&self.surface_epoch)
            || self
                .input_token
                .as_deref()
                .is_some_and(|token| !identity(token, 128))
            || !(12..=MAX_PNG_BYTES.div_ceil(3) * 4).contains(&self.png_base64.len())
        {
            return Err("E_BACKEND_UNAVAILABLE");
        }
        let (width, height) = (bounds.width, bounds.height);
        if !(1..=MAX_SOURCE_DIMENSION).contains(&width)
            || !(1..=MAX_SOURCE_DIMENSION).contains(&height)
        {
            return Err("E_BACKEND_UNAVAILABLE");
        }
        if width * height > MAX_SOURCE_PIXELS {
            return Err("E_RESOURCE_LIMIT");
        }
        let masks: Vec<_> = permission.mask_regions.iter().map(region).collect();
        if masks.iter().any(|mask| !mask.fits(width, height)) {
            return Err("E_PRIVACY_BLOCKED");
        }
        let data = STANDARD
            .decode(&self.png_base64)
            .map_err(|_| "E_BACKEND_UNAVAILABLE")?;
        if data.len() > MAX_PNG_BYTES {
            return Err("E_RESOURCE_LIMIT");
        }
        let png =
            transform_png(&data, width, height, Transform::Mask(&masks)).map_err(|error| {
                match error {
                    CodecError::Invalid => "E_BACKEND_UNAVAILABLE",
                    CodecError::Limit => "E_RESOURCE_LIMIT",
                    CodecError::Processing => "E_INTERNAL",
                }
            })?;
        let mut methods = Vec::new();
        if self.redacted {
            methods.push(RedactionMethod::NativeControls);
        }
        if !masks.is_empty() {
            methods.push(RedactionMethod::ConfiguredRegions);
        }
        let scope = if self.redacted {
            RedactionScope::DetectedRegions
        } else if !masks.is_empty() {
            RedactionScope::ConfiguredRegions
        } else {
            RedactionScope::Unredacted
        };
        Ok(ProtectedImage {
            png,
            captured_at: self.captured_at,
            coordinate_space: self.coordinate_space,
            source_to_desktop: Some(self.source_to_desktop),
            surface_epoch: Some(self.surface_epoch),
            input_token: self.input_token,
            viewport: self.viewport,
            redacted: !methods.is_empty(),
            redaction: Some(Redaction {
                scope,
                methods,
                complete: false,
            }),
        })
    }
}

fn present_input_token<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<String>, D::Error> {
    String::deserialize(input).map(Some)
}

fn positive(value: f64) -> bool {
    value.is_finite() && value > 0.0
}

fn identity(value: &str, max: usize) -> bool {
    (1..=max).contains(&value.len()) && !value.chars().any(char::is_control)
}

pub fn valid_surface_epoch(value: &str) -> bool {
    identity(value, 256)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, from_value, json};

    fn wire() -> Value {
        json!({
            "png_base64": "iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAAEElEQVR4nGP4z8AARAwQCgAf7gP9i18U1AAAAABJRU5ErkJggg==",
            "captured_at":"2026-11-28T22:00:00.000Z", "coordinate_space":"window_pixels",
            "viewport":{"width":2,"height":2,"scroll_x":0,"scroll_y":0,"device_scale_factor":1.0},
            "source_to_desktop":{"origin_x":-10.0,"origin_y":20.0,"scale_x":1.0,"scale_y":1.0,
                "coordinate_space":if cfg!(target_os = "macos") {"desktop_points_top_left"} else {"desktop_physical_pixels"}},
            "surface_epoch":"fixture-generation", "redacted":false,
        })
    }

    fn permission(mask: Value) -> VisualPermission {
        from_value(json!({"enabled":true,"allowUnredacted":true,"maskRegions":[mask]})).unwrap()
    }

    #[test]
    fn only_normalized_png_with_configured_masks_leaves_the_adapter() {
        let mask = permission(json!({"x":0,"y":0,"width":1,"height":1}));
        assert!(mask.valid());
        let raw: WireCapture = from_value(wire()).unwrap();
        let source = STANDARD.decode(&raw.png_base64).unwrap();
        let protected = raw.protect(&mask).unwrap();
        assert!(protected.redacted);
        assert_ne!(protected.png, source);
        assert_eq!(
            serde_json::to_value(protected.redaction).unwrap(),
            json!({
                "scope":"configured_regions", "methods":["configured_regions"], "complete":false,
            })
        );
        let outside = permission(json!({"x":2,"y":0,"width":1,"height":1}));
        assert!(outside.valid());
        assert_eq!(
            from_value::<WireCapture>(wire())
                .unwrap()
                .protect(&outside)
                .err(),
            Some("E_PRIVACY_BLOCKED")
        );
        assert!(!permission(json!({"x":4096,"y":0,"width":1,"height":1})).valid());
    }

    #[test]
    fn rejects_null_tokens_and_extra_helper_metadata() {
        let mut raw = wire();
        raw["input_token"] = Value::Null;
        assert!(from_value::<WireCapture>(raw).is_err());
        let mut raw = wire();
        raw["viewport"]["extra"] = json!(true);
        assert!(from_value::<WireCapture>(raw).is_err());
        let mut raw = wire();
        raw["source_to_desktop"]["app_path"] = json!("extension helper data");
        assert!(from_value::<WireCapture>(raw).is_err());
    }
}
