use adl_visual_codec::{CodecError, Region, Transform, transform_png};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use uuid::Uuid;

#[derive(Clone, Debug)]
pub struct VisualOwner {
    pub session_id: String,
    pub target_id: String,
    pub revision: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CoordinateSpace {
    ViewportCssPixels,
    WindowPixels,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DesktopCoordinateSpace {
    DesktopPointsTopLeft,
    DesktopPhysicalPixels,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DesktopTransform {
    pub origin_x: f64,
    pub origin_y: f64,
    pub scale_x: f64,
    pub scale_y: f64,
    pub coordinate_space: DesktopCoordinateSpace,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Viewport {
    pub width: u32,
    pub height: u32,
    pub scroll_x: f64,
    pub scroll_y: f64,
    pub device_scale_factor: f64,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RedactionScope {
    DetectedRegions,
    ConfiguredRegions,
    Unredacted,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RedactionMethod {
    Controls,
    Frames,
    SensitiveLabels,
    TextPatterns,
    ConfiguredSelectors,
    NativeControls,
    ConfiguredRegions,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Redaction {
    pub scope: RedactionScope,
    pub methods: Vec<RedactionMethod>,
    pub complete: bool,
}

/// A capture that its adapter has already redacted as required and normalized with the PNG codec.
pub struct ProtectedImage {
    pub png: Vec<u8>,
    pub captured_at: String,
    pub coordinate_space: CoordinateSpace,
    pub source_to_desktop: Option<DesktopTransform>,
    pub surface_epoch: Option<String>,
    pub input_token: Option<String>,
    pub viewport: Viewport,
    pub redacted: bool,
    pub redaction: Option<Redaction>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Crop {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ViewOptions {
    pub region: Option<Crop>,
    pub max_dimension: Option<u32>,
    pub max_pixels: Option<u32>,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Size {
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct ViewOutput {
    pub width: u32,
    pub height: u32,
    pub source_pixels_per_output_x: f64,
    pub source_pixels_per_output_y: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct VisualMetadata {
    pub ok: bool,
    pub frame_id: String,
    pub session_id: String,
    pub target_id: String,
    pub revision: u64,
    pub captured_at: String,
    pub expires_at: String,
    pub media_type: &'static str,
    pub coordinate_space: CoordinateSpace,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_to_desktop: Option<DesktopTransform>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub surface_epoch: Option<String>,
    #[serde(skip)]
    pub input_token: Option<String>,
    pub viewport: Viewport,
    pub source: Size,
    pub region: Crop,
    pub output: ViewOutput,
    pub redacted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub redaction: Option<Redaction>,
    pub estimated_patch_tokens: u32,
    pub token_estimate_basis: &'static str,
}

pub struct VisualObservation {
    pub metadata: VisualMetadata,
    pub png: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VisualError {
    Invalid,
    Limit,
    Target,
    Stale,
    Cancelled,
    Internal,
}

impl VisualError {
    pub fn code(self) -> &'static str {
        match self {
            Self::Invalid => "E_INVALID_ARGUMENT",
            Self::Limit => "E_RESOURCE_LIMIT",
            Self::Target => "E_TARGET_NOT_FOUND",
            Self::Stale => "E_STALE_STATE",
            Self::Cancelled => "E_CANCELLED",
            Self::Internal => "E_INTERNAL",
        }
    }
}

const MAX_FRAMES: usize = 16;
const MAX_TOTAL_BYTES: usize = 32 * 1024 * 1024;
const MAX_SOURCE_BYTES: usize = 8 * 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 6 * 1024 * 1024;
const MAX_DIMENSION: u32 = 4096;
const MAX_SOURCE_PIXELS: u32 = 4_194_304;
const MAX_PENDING_OPERATIONS: usize = 32;
const MAX_PENDING_BYTES: usize = 64 * 1024 * 1024;
const CANCEL_POLL: Duration = Duration::from_millis(20);
pub const FRAME_TTL: Duration = Duration::from_secs(60);

fn valid_id(id: &str) -> bool {
    let Some(value) = id.strip_prefix("f_").filter(|value| value.len() == 36) else {
        return false;
    };
    Uuid::try_parse(value).is_ok_and(|uuid| {
        uuid.hyphenated()
            .encode_lower(&mut Uuid::encode_buffer())
            .as_bytes()
            == value.as_bytes()
    })
}

fn valid_id_part(value: Option<&str>, max_utf16: usize) -> bool {
    value.is_none_or(|value| {
        !value.is_empty() && value.encode_utf16().take(max_utf16 + 1).count() <= max_utf16
    })
}

fn positive(value: f64) -> bool {
    value.is_finite() && value > 0.0
}

fn valid_timestamp(value: &str) -> bool {
    // The capture adapter supplies a validated ISO datetime. Expiry uses a local Instant.
    !value.is_empty() && value.len() <= 64
}

fn validate_capture(
    owner: &VisualOwner,
    image: &ProtectedImage,
    expires_at: &str,
) -> Result<(), VisualError> {
    if owner.session_id.is_empty()
        || owner.target_id.is_empty()
        || owner.revision == 0
        || image.png.is_empty()
        || !valid_id_part(image.surface_epoch.as_deref(), 256)
        || !valid_id_part(image.input_token.as_deref(), 128)
        || !valid_timestamp(&image.captured_at)
        || !valid_timestamp(expires_at)
        || image
            .redaction
            .as_ref()
            .is_some_and(|value| value.complete || value.methods.len() > 8)
    {
        return Err(VisualError::Invalid);
    }

    match image.source_to_desktop {
        Some(value)
            if !value.origin_x.is_finite()
                || !value.origin_y.is_finite()
                || !positive(value.scale_x)
                || !positive(value.scale_y) =>
        {
            return Err(VisualError::Invalid);
        }
        None if image.coordinate_space == CoordinateSpace::WindowPixels => {
            return Err(VisualError::Invalid);
        }
        _ => {}
    }

    let viewport = image.viewport;
    if viewport.width == 0
        || viewport.height == 0
        || !viewport.scroll_x.is_finite()
        || !viewport.scroll_y.is_finite()
        || !positive(viewport.device_scale_factor)
    {
        return Err(VisualError::Invalid);
    }
    if viewport.width > MAX_DIMENSION
        || viewport.height > MAX_DIMENSION
        || viewport.width * viewport.height > MAX_SOURCE_PIXELS
        || image.png.len() > MAX_SOURCE_BYTES
    {
        return Err(VisualError::Limit);
    }
    Ok(())
}

struct Frame {
    id: String,
    owner: VisualOwner,
    png: Box<[u8]>,
    captured_at: String,
    expires_at: String,
    coordinate_space: CoordinateSpace,
    source_to_desktop: Option<DesktopTransform>,
    surface_epoch: Option<String>,
    input_token: Option<String>,
    viewport: Viewport,
    redacted: bool,
    redaction: Option<Redaction>,
    retained_at: Instant,
}

impl Frame {
    fn expired(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.retained_at) >= FRAME_TTL
    }

    fn metadata(&self, region: Crop, width: u32, height: u32) -> VisualMetadata {
        VisualMetadata {
            ok: true,
            frame_id: self.id.clone(),
            session_id: self.owner.session_id.clone(),
            target_id: self.owner.target_id.clone(),
            revision: self.owner.revision,
            captured_at: self.captured_at.clone(),
            expires_at: self.expires_at.clone(),
            media_type: "image/png",
            coordinate_space: self.coordinate_space,
            source_to_desktop: self.source_to_desktop,
            surface_epoch: self.surface_epoch.clone(),
            input_token: self.input_token.clone(),
            viewport: self.viewport,
            source: Size {
                width: self.viewport.width,
                height: self.viewport.height,
            },
            region,
            output: ViewOutput {
                width,
                height,
                source_pixels_per_output_x: f64::from(region.width) / f64::from(width),
                source_pixels_per_output_y: f64::from(region.height) / f64::from(height),
            },
            redacted: self.redacted,
            redaction: self.redaction.clone(),
            estimated_patch_tokens: width.div_ceil(32) * height.div_ceil(32),
            token_estimate_basis: "32px_grid_not_model_billing",
        }
    }
}

struct Pending {
    session_id: String,
    bytes: usize,
    aborted: Arc<AtomicBool>,
    waiting_for_codec: bool,
}

#[derive(Default)]
struct State {
    frames: VecDeque<Arc<Frame>>,
    retained_bytes: usize,
    pending: Vec<Pending>,
    codec_busy: bool,
}

impl State {
    fn retain_frames(&mut self, mut keep: impl FnMut(&Frame) -> bool) {
        self.frames.retain(|frame| {
            if keep(frame) {
                true
            } else {
                self.retained_bytes -= frame.png.len();
                false
            }
        });
    }

    fn frame(
        &mut self,
        session_id: &str,
        frame_id: &str,
        now: Instant,
    ) -> Result<Arc<Frame>, VisualError> {
        let frame = self
            .frames
            .iter()
            .find(|frame| frame.id == frame_id && frame.owner.session_id == session_id)
            .ok_or(VisualError::Target)?;
        if frame.expired(now) {
            self.retain_frames(|current| current.id != frame_id);
            return Err(VisualError::Target);
        }
        Ok(Arc::clone(frame))
    }

    fn evict(&mut self, incoming: usize, now: Instant) {
        self.retain_frames(|frame| !frame.expired(now));
        while self.frames.len() >= MAX_FRAMES || self.retained_bytes + incoming > MAX_TOTAL_BYTES {
            let frame = self
                .frames
                .pop_front()
                .expect("bounded incoming size and retained byte accounting");
            self.retained_bytes -= frame.png.len();
        }
    }
}

#[derive(Default)]
pub struct VisualStore {
    state: Mutex<State>,
    changed: Condvar,
}

struct PendingGuard<'a> {
    store: &'a VisualStore,
    aborted: Arc<AtomicBool>,
}

impl PendingGuard<'_> {
    fn check(&self) -> Result<(), VisualError> {
        if self.aborted.load(Ordering::Relaxed) {
            return Err(VisualError::Cancelled);
        }
        Ok(())
    }
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.store.state.lock().expect("visual state");
        state
            .pending
            .retain(|entry| !Arc::ptr_eq(&entry.aborted, &self.aborted));
        self.store.changed.notify_all();
    }
}

struct CodecGuard<'a>(&'a VisualStore);

impl Drop for CodecGuard<'_> {
    fn drop(&mut self) {
        self.0.state.lock().expect("visual state").codec_busy = false;
        self.0.changed.notify_all();
    }
}

struct FrameView<'a> {
    frame: Arc<Frame>,
    pending: PendingGuard<'a>,
    crop: Crop,
    region: Region,
    width: u32,
    height: u32,
    unchanged: bool,
}

impl VisualStore {
    fn register(
        &self,
        state: &mut State,
        session_id: &str,
        bytes: usize,
        waiting_for_codec: bool,
    ) -> Result<PendingGuard<'_>, VisualError> {
        let pending_bytes: usize = state.pending.iter().map(|entry| entry.bytes).sum();
        if state.pending.len() >= MAX_PENDING_OPERATIONS
            || pending_bytes + bytes > MAX_PENDING_BYTES
        {
            return Err(VisualError::Limit);
        }
        let aborted = Arc::new(AtomicBool::new(false));
        state.pending.push(Pending {
            session_id: session_id.to_owned(),
            bytes,
            aborted: Arc::clone(&aborted),
            waiting_for_codec,
        });
        Ok(PendingGuard {
            store: self,
            aborted,
        })
    }

    fn wait_for_codec(
        &self,
        pending: &PendingGuard<'_>,
        cancelled: &impl Fn() -> bool,
    ) -> Result<CodecGuard<'_>, VisualError> {
        loop {
            if cancelled() {
                return Err(VisualError::Cancelled);
            }
            let mut state = self.state.lock().expect("visual state");
            pending.check()?;
            if !state.codec_busy {
                let next = state.pending.iter_mut().find(|entry| {
                    entry.waiting_for_codec && !entry.aborted.load(Ordering::Relaxed)
                });
                if let Some(next) =
                    next.filter(|entry| Arc::ptr_eq(&entry.aborted, &pending.aborted))
                {
                    next.waiting_for_codec = false;
                    state.codec_busy = true;
                    return Ok(CodecGuard(self));
                }
            }
            drop(
                self.changed
                    .wait_timeout(state, CANCEL_POLL)
                    .expect("visual state"),
            );
        }
    }

    pub fn record(
        &self,
        owner: VisualOwner,
        image: ProtectedImage,
        expires_at: String,
        cancelled: impl Fn() -> bool,
    ) -> Result<String, VisualError> {
        if cancelled() {
            return Err(VisualError::Cancelled);
        }
        validate_capture(&owner, &image, &expires_at)?;
        let pending = self.register(
            &mut self.state.lock().expect("visual state"),
            &owner.session_id,
            image.png.len(),
            false,
        )?;
        let png = image.png.into_boxed_slice();
        let id = format!("f_{}", Uuid::new_v4());
        if cancelled() {
            return Err(VisualError::Cancelled);
        }

        let mut state = self.state.lock().expect("visual state");
        pending.check()?;
        let now = Instant::now();
        state.evict(png.len(), now);
        state.retained_bytes += png.len();
        state.frames.push_back(Arc::new(Frame {
            id: id.clone(),
            owner,
            png,
            captured_at: image.captured_at,
            expires_at,
            coordinate_space: image.coordinate_space,
            source_to_desktop: image.source_to_desktop,
            surface_epoch: image.surface_epoch,
            input_token: image.input_token,
            viewport: image.viewport,
            redacted: image.redacted,
            redaction: image.redaction,
            retained_at: now,
        }));
        Ok(id)
    }

    pub fn view(
        &self,
        session_id: &str,
        frame_id: &str,
        options: ViewOptions,
        cancelled: impl Fn() -> bool,
    ) -> Result<VisualObservation, VisualError> {
        if cancelled() {
            return Err(VisualError::Cancelled);
        }
        if session_id.is_empty() || !valid_id(frame_id) {
            return Err(VisualError::Target);
        }
        let max_dimension = options.max_dimension.unwrap_or(1024);
        let max_pixels = options.max_pixels.unwrap_or(1_048_576);
        if !(64..=2048).contains(&max_dimension)
            || !(4096..=MAX_SOURCE_PIXELS).contains(&max_pixels)
            || options
                .region
                .is_some_and(|region| region.width == 0 || region.height == 0)
        {
            return Err(VisualError::Invalid);
        }

        let view = {
            let mut state = self.state.lock().expect("visual state");
            let frame = state.frame(session_id, frame_id, Instant::now())?;
            let Viewport { width, height, .. } = frame.viewport;
            let crop = options.region.unwrap_or(Crop {
                x: 0,
                y: 0,
                width,
                height,
            });
            let region = Region {
                x: crop.x,
                y: crop.y,
                width: crop.width,
                height: crop.height,
            };
            if !region.fits(width, height) {
                return Err(VisualError::Invalid);
            }

            let region_width = f64::from(crop.width);
            let region_height = f64::from(crop.height);
            let scale = 1.0_f64
                .min(f64::from(max_dimension) / region_width)
                .min(f64::from(max_dimension) / region_height)
                .min((f64::from(max_pixels) / (region_width * region_height)).sqrt());
            let output_width = ((region_width * scale).floor() as u32).max(1);
            let output_height = ((region_height * scale).floor() as u32).max(1);
            let unchanged = output_width == width && output_height == height;
            let pending = self.register(&mut state, session_id, frame.png.len(), !unchanged)?;
            FrameView {
                frame,
                pending,
                crop,
                region,
                width: output_width,
                height: output_height,
                unchanged,
            }
        };

        let frame = &view.frame;
        let rendered = if view.unchanged {
            if frame.png.len() > MAX_OUTPUT_BYTES {
                return Err(VisualError::Limit);
            }
            Ok(frame.png.to_vec())
        } else {
            let _codec = self.wait_for_codec(&view.pending, &cancelled)?;
            transform_png(
                &frame.png,
                frame.viewport.width,
                frame.viewport.height,
                Transform::View {
                    region: view.region,
                    width: view.width,
                    height: view.height,
                },
            )
            .map_err(|error| match error {
                CodecError::Invalid => VisualError::Invalid,
                CodecError::Limit => VisualError::Limit,
                CodecError::Processing => VisualError::Internal,
            })
        };
        if cancelled() {
            return Err(VisualError::Cancelled);
        }
        view.pending.check()?;
        let png = rendered?;
        if png.len() > MAX_OUTPUT_BYTES {
            return Err(VisualError::Limit);
        }
        let metadata = frame.metadata(view.crop, view.width, view.height);
        let mut state = self.state.lock().expect("visual state");
        view.pending.check()?;
        let stored = state.frame(session_id, frame_id, Instant::now())?;
        if !Arc::ptr_eq(&stored, frame) {
            return Err(VisualError::Target);
        }
        Ok(VisualObservation { metadata, png })
    }

    pub fn assert_retained(
        &self,
        session_id: &str,
        frame_id: &str,
        max_age: Option<Duration>,
    ) -> Result<(), VisualError> {
        self.assert_retained_with_clock(session_id, frame_id, max_age, Instant::now)
    }

    pub fn input_reference(
        &self,
        session_id: &str,
        frame_id: &str,
        max_age: Duration,
    ) -> Result<VisualMetadata, VisualError> {
        let now = Instant::now();
        let frame = self
            .state
            .lock()
            .expect("visual state")
            .frame(session_id, frame_id, now)?;
        if now.saturating_duration_since(frame.retained_at) > max_age {
            return Err(VisualError::Stale);
        }
        let Viewport { width, height, .. } = frame.viewport;
        Ok(frame.metadata(
            Crop {
                x: 0,
                y: 0,
                width,
                height,
            },
            width,
            height,
        ))
    }

    pub fn assert_all_retained(
        &self,
        session_id: &str,
        frames: &[String],
    ) -> Result<(), VisualError> {
        let mut state = self.state.lock().expect("visual state");
        let now = Instant::now();
        for frame in frames {
            state.frame(session_id, frame, now)?;
        }
        Ok(())
    }

    fn assert_retained_with_clock(
        &self,
        session_id: &str,
        frame_id: &str,
        max_age: Option<Duration>,
        clock: impl FnOnce() -> Instant,
    ) -> Result<(), VisualError> {
        let mut state = self.state.lock().expect("visual state");
        let now = clock();
        let frame = state.frame(session_id, frame_id, now)?;
        if max_age.is_some_and(|max_age| now.saturating_duration_since(frame.retained_at) > max_age)
        {
            return Err(VisualError::Stale);
        }
        Ok(())
    }

    pub fn discard(&self, session_id: &str, frame_id: &str) {
        self.state
            .lock()
            .expect("visual state")
            .retain_frames(|frame| frame.owner.session_id != session_id || frame.id != frame_id);
    }

    pub fn discard_all(&self, session_id: &str, frames: &[String]) {
        self.state
            .lock()
            .expect("visual state")
            .retain_frames(|frame| {
                frame.owner.session_id != session_id || !frames.contains(&frame.id)
            });
    }

    pub fn drop_session(&self, session_id: &str) {
        self.remove_session(Some(session_id));
    }

    pub fn clear(&self) {
        self.remove_session(None);
    }

    fn remove_session(&self, session_id: Option<&str>) {
        let mut state = self.state.lock().expect("visual state");
        for entry in &state.pending {
            if session_id.is_none_or(|id| entry.session_id == id) {
                // The job retains its quota until its buffers and operation guard are dropped.
                entry.aborted.store(true, Ordering::Relaxed);
            }
        }
        state.retain_frames(|frame| session_id.is_some_and(|id| frame.owner.session_id != id));
        self.changed.notify_all();
    }

    pub fn prune(&self) {
        let now = Instant::now();
        self.state
            .lock()
            .expect("visual state")
            .retain_frames(|frame| !frame.expired(now));
    }
}

#[cfg(test)]
mod contract_tests {
    use super::*;
    use std::{cell::Cell, sync::mpsc, thread};

    const PNG: &[u8] = &[
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 130, 0, 0, 0, 80, 8,
        2, 0, 0, 0, 90, 151, 58, 142, 0, 0, 0, 138, 73, 68, 65, 84, 120, 218, 237, 209, 1, 9, 0, 0,
        8, 4, 177, 143, 104, 48, 115, 154, 195, 24, 34, 12, 46, 193, 45, 213, 163, 243, 98, 1, 6,
        97, 192, 32, 12, 24, 132, 1, 131, 48, 96, 16, 6, 12, 194, 128, 65, 24, 48, 8, 3, 6, 97,
        192, 32, 12, 24, 132, 1, 131, 48, 96, 16, 6, 12, 194, 128, 65, 24, 48, 8, 131, 48, 96, 16,
        6, 12, 194, 128, 65, 24, 48, 8, 3, 6, 97, 192, 32, 12, 24, 132, 1, 131, 48, 96, 16, 6, 12,
        194, 128, 65, 24, 48, 8, 3, 6, 97, 192, 32, 12, 24, 132, 1, 131, 11, 24, 132, 1, 131, 48,
        96, 16, 6, 12, 194, 128, 65, 24, 48, 8, 3, 6, 97, 248, 219, 2, 121, 162, 109, 106, 217,
        196, 253, 172, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];
    const CAPTURED_AT: &str = "2026-11-29T01:40:00.000Z";
    const EXPIRES_AT: &str = "2026-11-29T01:41:00.000Z";

    fn owner(session: &str) -> VisualOwner {
        VisualOwner {
            session_id: session.into(),
            target_id: "shared-target".into(),
            revision: 7,
        }
    }

    fn image() -> ProtectedImage {
        ProtectedImage {
            png: PNG.to_vec(),
            captured_at: CAPTURED_AT.into(),
            coordinate_space: CoordinateSpace::WindowPixels,
            source_to_desktop: Some(DesktopTransform {
                origin_x: -100.0,
                origin_y: 20.0,
                scale_x: 0.5,
                scale_y: 2.0,
                coordinate_space: DesktopCoordinateSpace::DesktopPointsTopLeft,
            }),
            surface_epoch: Some("epoch-1".into()),
            input_token: Some("input-token-1".into()),
            viewport: Viewport {
                width: 130,
                height: 80,
                scroll_x: 0.0,
                scroll_y: 0.0,
                device_scale_factor: 2.0,
            },
            redacted: true,
            redaction: None,
        }
    }

    fn retain(store: &VisualStore, session: &str) -> String {
        store
            .record(owner(session), image(), EXPIRES_AT.into(), || false)
            .unwrap()
    }

    fn error<T>(result: Result<T, VisualError>, expected: VisualError) {
        assert_eq!(result.err(), Some(expected));
    }

    #[test]
    fn crop_resize_keeps_wire_metadata_and_image_outside_json() {
        let store = VisualStore::default();
        let id = retain(&store, "session-1");
        let uuid = uuid::Uuid::parse_str(id.strip_prefix("f_").unwrap()).unwrap();
        assert_eq!(uuid.get_version_num(), 4);
        assert_eq!(id, format!("f_{uuid}"));
        let exact = store
            .view("session-1", &id, ViewOptions::default(), || false)
            .unwrap();
        assert_eq!(exact.png, PNG);
        let view = store
            .view(
                "session-1",
                &id,
                ViewOptions {
                    region: Some(Crop {
                        x: 5,
                        y: 9,
                        width: 120,
                        height: 60,
                    }),
                    max_dimension: Some(64),
                    max_pixels: Some(4096),
                },
                || false,
            )
            .unwrap();
        assert_eq!(&view.png[16..24], &[0, 0, 0, 64, 0, 0, 0, 32]);
        assert_eq!(view.metadata.input_token.as_deref(), Some("input-token-1"));
        let metadata = serde_json::to_value(view.metadata).unwrap();
        assert_eq!(
            metadata,
            serde_json::json!({
                "ok": true, "session_id": "session-1", "target_id": "shared-target", "revision": 7,
                "frame_id": id, "captured_at": CAPTURED_AT, "expires_at": EXPIRES_AT, "media_type": "image/png",
                "coordinate_space": "window_pixels",
                "source_to_desktop": {
                    "origin_x": -100.0, "origin_y": 20.0, "scale_x": 0.5, "scale_y": 2.0,
                    "coordinate_space": "desktop_points_top_left",
                },
                "surface_epoch": "epoch-1",
                "viewport": {"width":130, "height":80, "scroll_x":0.0, "scroll_y":0.0, "device_scale_factor":2.0},
                "source": {"width":130, "height":80}, "region": {"x":5, "y":9, "width":120, "height":60},
                "output": {"width":64,"height":32,"source_pixels_per_output_x":1.875,"source_pixels_per_output_y":1.875},
                "redacted": true, "estimated_patch_tokens": 2, "token_estimate_basis": "32px_grid_not_model_billing",
            })
        );
    }

    #[test]
    fn ownership_is_session_exact_and_eviction_is_insertion_order() {
        let store = VisualStore::default();
        let first = retain(&store, "session-1");
        let second = retain(&store, "session-2");
        error(
            store.view("session-2", &first, ViewOptions::default(), || false),
            VisualError::Target,
        );
        error(
            store.view(
                "session-1",
                &first.to_uppercase(),
                ViewOptions::default(),
                || false,
            ),
            VisualError::Target,
        );
        store.discard("session-2", &first);
        assert!(store.assert_retained("session-1", &first, None).is_ok());
        for _ in 0..14 {
            retain(&store, "session-2");
        }
        assert!(store.assert_retained("session-1", &first, None).is_ok());
        let latest = retain(&store, "session-1");
        error(
            store.assert_retained("session-1", &first, None),
            VisualError::Target,
        );
        store.drop_session("session-2");
        error(
            store.assert_retained("session-2", &second, None),
            VisualError::Target,
        );
        assert!(
            store
                .assert_retained("session-1", &latest, Some(Duration::from_secs(60)))
                .is_ok()
        );
        store.clear();
        error(
            store.assert_retained("session-1", &latest, None),
            VisualError::Target,
        );
    }

    #[test]
    fn rejects_invalid_capture_and_view_arguments() {
        let store = VisualStore::default();
        let mut bad_image = image();
        bad_image.source_to_desktop = None;
        error(
            store.record(owner("session"), bad_image, EXPIRES_AT.into(), || false),
            VisualError::Invalid,
        );
        let mut bad_image = image();
        bad_image.viewport.device_scale_factor = f64::NAN;
        error(
            store.record(owner("session"), bad_image, EXPIRES_AT.into(), || false),
            VisualError::Invalid,
        );
        let mut large = image();
        large.png.resize(8 * 1024 * 1024 + 1, 0);
        error(
            store.record(owner("session"), large, EXPIRES_AT.into(), || false),
            VisualError::Limit,
        );
        let id = retain(&store, "session");
        let options = ViewOptions {
            max_dimension: Some(63),
            ..ViewOptions::default()
        };
        error(
            store.view("session", &id, options, || false),
            VisualError::Invalid,
        );
        let options = ViewOptions {
            region: Some(Crop {
                x: u32::MAX,
                y: 0,
                width: 1,
                height: 1,
            }),
            ..ViewOptions::default()
        };
        error(
            store.view("session", &id, options, || false),
            VisualError::Invalid,
        );
        let options = ViewOptions {
            max_pixels: Some(4095),
            ..ViewOptions::default()
        };
        error(
            store.view("session", &id, options, || false),
            VisualError::Invalid,
        );
    }

    #[test]
    fn cancellation_gates_publication_and_rechecks_after_transform() {
        let store = VisualStore::default();
        error(
            store.record(owner("session"), image(), EXPIRES_AT.into(), || true),
            VisualError::Cancelled,
        );
        let id = retain(&store, "session");
        error(
            store.view("session", &id, ViewOptions::default(), || true),
            VisualError::Cancelled,
        );
        let ticks = Cell::new(0);
        let options = ViewOptions {
            max_dimension: Some(64),
            ..ViewOptions::default()
        };
        error(
            store.view("session", &id, options, || {
                let previous = ticks.replace(ticks.get() + 1);
                previous >= 2
            }),
            VisualError::Cancelled,
        );
        assert_eq!(ticks.get(), 3);
        assert!(store.assert_retained("session", &id, None).is_ok());
    }

    #[test]
    fn dropping_session_after_transform_revokes_its_view_even_if_the_frame_was_discarded() {
        let store = VisualStore::default();
        let id = retain(&store, "session-1");
        let sibling = retain(&store, "session-2");
        let ticks = Cell::new(0);
        let options = ViewOptions {
            max_dimension: Some(64),
            ..ViewOptions::default()
        };
        error(
            store.view("session-1", &id, options, || {
                let previous = ticks.replace(ticks.get() + 1);
                if previous == 2 {
                    store.discard("session-1", &id);
                    store.drop_session("session-1");
                }
                false
            }),
            VisualError::Cancelled,
        );
        assert!(store.assert_retained("session-2", &sibling, None).is_ok());
    }

    #[test]
    fn late_discard_denies_a_view_and_reentrant_close_denies_a_record() {
        let store = VisualStore::default();
        let id = retain(&store, "session");
        let ticks = Cell::new(0);
        error(
            store.view("session", &id, ViewOptions::default(), || {
                if ticks.replace(ticks.get() + 1) == 1 {
                    store.discard("session", &id);
                }
                false
            }),
            VisualError::Target,
        );
        let ticks = Cell::new(0);
        error(
            store.record(owner("session"), image(), EXPIRES_AT.into(), || {
                if ticks.replace(ticks.get() + 1) == 1 {
                    store.drop_session("session");
                }
                false
            }),
            VisualError::Cancelled,
        );
        assert!(store.state.lock().unwrap().frames.is_empty());
    }

    #[test]
    fn ttl_and_max_age_use_monotonic_time_with_precise_boundaries() {
        let store = VisualStore::default();
        let id = retain(&store, "session");
        let start = store.state.lock().unwrap().frames[0].retained_at;
        let max_age = Duration::from_secs(30);
        assert!(
            store
                .assert_retained_with_clock("session", &id, Some(max_age), || start + max_age)
                .is_ok()
        );
        error(
            store.assert_retained_with_clock("session", &id, Some(max_age), || {
                start + max_age + Duration::from_nanos(1)
            }),
            VisualError::Stale,
        );
        assert!(
            store
                .assert_retained_with_clock("session", &id, None, || start + FRAME_TTL
                    - Duration::from_nanos(1))
                .is_ok()
        );
        error(
            store.assert_retained_with_clock("session", &id, Some(max_age), || start + FRAME_TTL),
            VisualError::Target,
        );
        assert_eq!(store.state.lock().unwrap().retained_bytes, 0);
    }

    #[test]
    fn exact_source_and_retention_quotas_and_output_ceiling() {
        let store = VisualStore::default();
        let mut ids = Vec::new();
        for _ in 0..5 {
            let mut capture = image();
            // This exercises lengths at the trusted normalized-input boundary without decoding.
            capture.png.resize(MAX_SOURCE_BYTES, 0);
            ids.push(
                store
                    .record(owner("session"), capture, EXPIRES_AT.into(), || false)
                    .unwrap(),
            );
        }
        assert_eq!(store.state.lock().unwrap().retained_bytes, MAX_TOTAL_BYTES);
        error(
            store.assert_retained("session", &ids[0], None),
            VisualError::Target,
        );
        assert!(store.assert_retained("session", &ids[1], None).is_ok());
        error(
            store.view("session", &ids[4], ViewOptions::default(), || false),
            VisualError::Limit,
        );

        let mut capture = image();
        capture.png.resize(MAX_OUTPUT_BYTES, 0);
        let exact = store
            .record(owner("session"), capture, EXPIRES_AT.into(), || false)
            .unwrap();
        assert_eq!(
            store
                .view("session", &exact, ViewOptions::default(), || false)
                .unwrap()
                .png
                .len(),
            MAX_OUTPUT_BYTES
        );
    }

    #[test]
    fn closing_waiting_resize_returns_before_the_current_codec_operation_finishes() {
        let store = VisualStore::default();
        let id = retain(&store, "waiting");
        let holder = store
            .register(&mut store.state.lock().unwrap(), "holder", PNG.len(), true)
            .unwrap();
        let codec = store.wait_for_codec(&holder, &|| false).unwrap();
        thread::scope(|scope| {
            let (admitted_tx, admitted_rx) = mpsc::sync_channel(1);
            let (finished_tx, finished_rx) = mpsc::sync_channel(1);
            let store = &store;
            scope.spawn(move || {
                let ticks = Cell::new(0);
                let options = ViewOptions {
                    max_dimension: Some(64),
                    ..ViewOptions::default()
                };
                let result = store.view("waiting", &id, options, || {
                    if ticks.replace(ticks.get() + 1) == 1 {
                        admitted_tx.send(()).unwrap();
                    }
                    false
                });
                finished_tx.send(result.err()).unwrap();
            });
            let admitted = admitted_rx.recv_timeout(Duration::from_secs(2));
            store.drop_session("waiting");
            let finished = finished_rx.recv_timeout(Duration::from_secs(2));
            drop(codec);
            assert!(admitted.is_ok());
            assert_eq!(finished.unwrap(), Some(VisualError::Cancelled));
        });
    }

    #[test]
    fn cancelled_jobs_hold_their_pending_byte_quota_until_their_guards_drop() {
        let store = VisualStore::default();
        let mut holds = Vec::new();
        for _ in 0..(MAX_PENDING_BYTES / MAX_SOURCE_BYTES) {
            holds.push(
                store
                    .register(
                        &mut store.state.lock().unwrap(),
                        "old",
                        MAX_SOURCE_BYTES,
                        true,
                    )
                    .unwrap(),
            );
        }
        store.clear();
        assert!(
            holds
                .iter()
                .all(|hold| hold.check() == Err(VisualError::Cancelled))
        );
        error(
            store.record(owner("new"), image(), EXPIRES_AT.into(), || false),
            VisualError::Limit,
        );
        drop(holds);
        assert!(!retain(&store, "new").is_empty());
    }
}
