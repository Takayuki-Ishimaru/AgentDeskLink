use super::{
    Backend, CANCELLED, Engine, Failure, INTERNAL, INVALID, Permit, STALE, Session, SessionLease,
    TARGET, ToolReply, UNSUPPORTED, content, decode, non_null_optional,
};
use crate::{
    privacy::contains_private_text,
    visual_store::{
        CoordinateSpace, Crop, FRAME_TTL, ProtectedImage, Redaction, RedactionMethod,
        RedactionScope, ViewOptions, Viewport, VisualError, VisualObservation, VisualOwner,
        VisualStore,
    },
};
use adl_chromium_driver::DriverError;
use serde::Deserialize;
use serde_json::Value;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Instant, SystemTime},
};

mod sequence;

pub(super) const MAX_CAPTURE_REPLIES: usize = 2;
const CAPTURE_BLOCKED: Failure = Failure(
    "E_PRIVACY_BLOCKED",
    "Capture is unavailable under the current visual policy.",
);

pub(crate) struct CapturePublication {
    session_id: String,
    frames: Vec<String>,
    lease: Arc<SessionLease>,
    generation: Option<Arc<AtomicBool>>,
    unpublished: Option<Arc<VisualStore>>,
    input_executed: bool,
    _budget: Permit,
}

impl CapturePublication {
    pub(crate) fn sent(&mut self) {
        self.unpublished = None;
    }
}

impl Drop for CapturePublication {
    fn drop(&mut self) {
        if let Some(visuals) = &self.unpublished {
            visuals.discard_all(&self.session_id, &self.frames);
            if self.input_executed {
                self.lease.revoke();
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CaptureRequest {
    session_id: String,
    #[serde(default, deserialize_with = "non_null_optional")]
    frame_id: Option<String>,
    #[serde(default, deserialize_with = "non_null_optional")]
    region: Option<Crop>,
    #[serde(default, deserialize_with = "non_null_optional")]
    max_dimension: Option<u32>,
    #[serde(default, deserialize_with = "non_null_optional")]
    max_pixels: Option<u32>,
}

impl CaptureRequest {
    fn valid(&self) -> bool {
        self.frame_id
            .as_ref()
            .is_none_or(|id| (1..=100).contains(&id.len()))
            && self.region.as_ref().is_none_or(|region| {
                self.frame_id.is_some()
                    && region.x <= 4096
                    && region.y <= 4096
                    && (1..=4096).contains(&region.width)
                    && (1..=4096).contains(&region.height)
            })
            && self
                .max_dimension
                .is_none_or(|value| (64..=2048).contains(&value))
            && self
                .max_pixels
                .is_none_or(|value| (4096..=4_194_304).contains(&value))
    }
}

impl Engine {
    pub(super) fn capture_tool(&self, args: Value, cancelled: &AtomicBool) -> ToolReply {
        let reply = (|| -> Result<ToolReply, Failure> {
            self.check(cancelled)?;
            let request = decode(args)?;
            let budget = Permit::reserve(&self.visual_outputs, MAX_CAPTURE_REPLIES)?;
            let (observation, capture) = self.capture(request, cancelled, budget)?;
            let text = serde_json::to_string(&observation.metadata).map_err(|_| INTERNAL)?;
            let value = adl_mcp_protocol::engine::render_image(&text, &observation.png);
            if value["isError"] == true {
                return Ok(value.into());
            }
            self.check(cancelled)?;
            self.validate_capture(&capture)?;
            self.audit_event(crate::audit::Event::Capture {
                session_id: &capture.session_id,
            })?;
            Ok(ToolReply {
                value,
                capture: Some(capture),
            })
        })();
        reply.unwrap_or_else(|error| content(Err(error)).into())
    }

    pub(super) fn record_tool(&self, args: Value, cancelled: &AtomicBool) -> ToolReply {
        let reply = (|| -> Result<ToolReply, Failure> {
            let deadline = Instant::now() + sequence::TIME_LIMIT;
            let checkpoint = || {
                self.check(cancelled)?;
                if Instant::now() >= deadline {
                    return Err(super::TIMEOUT);
                }
                Ok(())
            };
            checkpoint()?;
            let request: sequence::Request = decode(args)?;
            let limits = request.limits()?;
            let budget = Permit::reserve(&self.visual_outputs, MAX_CAPTURE_REPLIES)?;
            let reference = self.session(&request.session_id)?;
            let mut session = self.lock(&reference, cancelled)?;
            let generation = self.capture_generation(&session)?;
            let lease = Arc::clone(&session.lease);
            let validation = || {
                checkpoint()?;
                if !capture_live(&lease, generation.as_deref()) {
                    return Err(TARGET);
                }
                Ok(())
            };
            let mut capture = CapturePublication {
                session_id: request.session_id.clone(),
                frames: Vec::new(),
                lease: Arc::clone(&lease),
                generation: generation.clone(),
                unpublished: Some(Arc::clone(&self.visuals)),
                input_executed: false,
                _budget: budget,
            };
            let recorded = sequence::sample(limits, &validation, |options| {
                let frame = self.capture_new_frame(
                    &request.session_id,
                    &mut session,
                    options,
                    cancelled,
                    || validation().is_err(),
                )?;
                capture.frames.push(frame.metadata.frame_id.clone());
                Ok(frame)
            })?;
            let text = recorded.metadata()?;
            let frames = recorded.pngs();
            let value = adl_mcp_protocol::engine::render_images(&text, &frames);
            validation()?;
            if value["isError"] == true {
                return Ok(value.into());
            }
            self.validate_capture(&capture)?;
            Ok(ToolReply {
                value,
                capture: Some(capture),
            })
        })();
        reply.unwrap_or_else(|error| content(Err(error)).into())
    }

    pub(crate) fn validate_capture(&self, capture: &CapturePublication) -> Result<(), Failure> {
        let result = (|| {
            if !self.allowed() {
                return Err(CANCELLED);
            }
            if !capture_live(&capture.lease, capture.generation.as_deref()) {
                return Err(TARGET);
            }
            match capture.frames.as_slice() {
                [] => return Err(INTERNAL),
                [frame] => self
                    .visuals
                    .assert_retained(&capture.session_id, frame, None),
                frames => self
                    .visuals
                    .assert_all_retained(&capture.session_id, frames),
            }
            .map_err(visual_failure)
        })();
        result.map_err(|error| {
            if capture.input_executed {
                super::WRITE_UNCERTAIN
            } else {
                error
            }
        })
    }

    pub(super) fn input_publication(
        &self,
        session: &Session,
        metadata: &crate::visual_store::VisualMetadata,
        budget: Permit,
        input_executed: bool,
    ) -> CapturePublication {
        let generation = match &session.backend {
            Backend::Desktop(desktop) => Some(desktop.capture_generation()),
            Backend::Browser { .. } => None,
        };
        CapturePublication {
            session_id: metadata.session_id.clone(),
            frames: vec![metadata.frame_id.clone()],
            lease: Arc::clone(&session.lease),
            generation,
            unpublished: Some(Arc::clone(&self.visuals)),
            input_executed,
            _budget: budget,
        }
    }

    fn capture(
        &self,
        request: CaptureRequest,
        cancelled: &AtomicBool,
        budget: Permit,
    ) -> Result<(VisualObservation, CapturePublication), Failure> {
        if !request.valid() {
            return Err(INVALID);
        }
        let reference = self.session(&request.session_id)?;
        let mut session = self.lock(&reference, cancelled)?;
        let generation = self.capture_generation(&session)?;
        let lease = Arc::clone(&session.lease);
        let options = ViewOptions {
            region: request.region,
            max_dimension: request.max_dimension,
            max_pixels: request.max_pixels,
        };
        let aborted = || self.check(cancelled).is_err();
        let unpublished = request
            .frame_id
            .is_none()
            .then(|| Arc::clone(&self.visuals));
        let observation = if let Some(frame) = request.frame_id {
            self.visuals
                .view(&request.session_id, &frame, options, aborted)
                .map_err(visual_failure)?
        } else {
            self.capture_new_frame(
                &request.session_id,
                &mut session,
                options,
                cancelled,
                aborted,
            )?
        };
        let capture = CapturePublication {
            session_id: request.session_id,
            frames: vec![observation.metadata.frame_id.clone()],
            lease,
            generation,
            unpublished,
            input_executed: false,
            _budget: budget,
        };
        Ok((observation, capture))
    }

    pub(super) fn has_browser_capture(&self) -> bool {
        self.targets.values().any(|target| target.visual_masks.is_some())
    }

    fn browser_capture_masks(&self, target: &str) -> Option<&[String]> {
        self.targets.get(target)?.visual_masks.as_deref()
    }

    fn capture_generation(&self, session: &Session) -> Result<Option<Arc<AtomicBool>>, Failure> {
        match &session.backend {
            Backend::Browser { .. } if self.browser_capture_masks(&session.target).is_some() => {
                Ok(None)
            }
            Backend::Desktop(_) if !cfg!(any(windows, target_os = "macos")) => Err(super::desktop_report::PLATFORM_UNSUPPORTED),
            Backend::Desktop(desktop) if desktop.capture_enabled => {
                Ok(Some(desktop.capture_generation()))
            }
            _ => Err(CAPTURE_BLOCKED),
        }
    }

    pub(super) fn capture_new_frame(
        &self,
        session_id: &str,
        session: &mut Session,
        options: ViewOptions,
        cancelled: &AtomicBool,
        aborted: impl Fn() -> bool,
    ) -> Result<VisualObservation, Failure> {
        if let Some(physical) = &mut session.physical {
            physical.latest_frame = None;
        }
        let image = self.capture_image(session_id, session, cancelled, &aborted)?;
        self.check(cancelled)?;
        let owner = VisualOwner {
            session_id: session_id.to_owned(),
            target_id: session.target.clone(),
            revision: session.revision,
        };
        let expires_at = timestamp(SystemTime::now() + FRAME_TTL);
        let frame = self
            .visuals
            .record(owner, image, expires_at, &aborted)
            .map_err(visual_failure)?;
        match self.visuals.view(session_id, &frame, options, aborted) {
            Ok(observation) => {
                if let Some(physical) = &mut session.physical
                    && observation.metadata.input_token.is_some()
                {
                    physical.latest_frame = Some(frame);
                }
                Ok(observation)
            }
            Err(error) => {
                self.visuals.discard(session_id, &frame);
                Err(visual_failure(error))
            }
        }
    }

    /// A cancelled or timed-out measurement stops the capture; any other failure only means "no gesture surface".
    fn measure_gesture_surfaces(
        &self,
        driver: &mut adl_chromium_driver::Chromium,
        surfaces: &[adl_chromium_driver::GestureSurface],
        cancelled: &AtomicBool,
    ) -> Result<Option<adl_chromium_driver::GestureGeometry>, Failure> {
        match driver.measure_gesture_surfaces(surfaces, cancelled) {
            Ok(geometry) => Ok(Some(geometry)),
            Err(error @ (DriverError::Cancelled | DriverError::Timeout)) => {
                Err(self.browser_failure(error, cancelled))
            }
            Err(_) => Ok(None),
        }
    }

    fn capture_image(
        &self,
        session_id: &str,
        session: &mut Session,
        cancelled: &AtomicBool,
        aborted: &impl Fn() -> bool,
    ) -> Result<ProtectedImage, Failure> {
        if let Backend::Browser { driver, .. } = &mut session.backend {
            let selectors = self.browser_capture_masks(&session.target).ok_or(CAPTURE_BLOCKED)?;
            let surfaces = self.targets.get(&session.target).and_then(|target| target.gestures.as_deref());
            let geometry = match surfaces {
                Some(surfaces) => self.measure_gesture_surfaces(driver, surfaces, cancelled)?,
                None => None,
            };
            let image = match driver.capture_masked_selectors_with_guard(
                selectors,
                &contains_private_text,
                cancelled,
                &|| !aborted(),
            ) {
                Ok(image) => image,
                Err(DriverError::Denied) => return Err(CAPTURE_BLOCKED),
                Err(error) => {
                    if error == DriverError::Browser {
                        driver.close();
                        session.lease.revoke();
                        self.invalidate_pending(session, STALE);
                        self.visuals.drop_session(session_id);
                    }
                    return Err(self.browser_failure(error, cancelled));
                }
            };
            // Gestures may only use geometry that held still across this capture.
            let surface_epoch = match (surfaces, geometry) {
                (Some(surfaces), Some(before)) => {
                    match self.measure_gesture_surfaces(driver, surfaces, cancelled)? {
                        Some(after) if after == before => {
                            let epoch = format!("g_{}", uuid::Uuid::new_v4());
                            driver.retain_gesture_geometry(epoch.clone(), before);
                            Some(epoch)
                        }
                        _ => {
                            driver.forget_gesture_geometry();
                            None
                        }
                    }
                }
                _ => None,
            };
            let mut methods = vec![
                RedactionMethod::Controls,
                RedactionMethod::Frames,
                RedactionMethod::SensitiveLabels,
                RedactionMethod::TextPatterns,
            ];
            if !selectors.is_empty() {
                methods.push(RedactionMethod::ConfiguredSelectors);
            }
            return Ok(ProtectedImage {
                png: image.png,
                captured_at: timestamp(SystemTime::now()),
                coordinate_space: CoordinateSpace::ViewportCssPixels,
                source_to_desktop: None,
                surface_epoch,
                input_token: None,
                viewport: Viewport {
                    width: image.width,
                    height: image.height,
                    scroll_x: image.scroll_x,
                    scroll_y: image.scroll_y,
                    device_scale_factor: 1.0,
                },
                redacted: true,
                redaction: Some(Redaction {
                    scope: RedactionScope::DetectedRegions,
                    methods,
                    complete: false,
                }),
            });
        }
        // The macOS capture-only helper exposes a geometry epoch through its
        // snapshot. Windows validates sensitive-control identity and window
        // geometry inside its capture transaction.
        let expected_epoch = if cfg!(target_os = "macos") {
            self.refresh_desktop(session, cancelled)?.surface_epoch
        } else {
            None
        };
        if aborted() {
            return Err(CANCELLED);
        }
        let Backend::Desktop(desktop) = &session.backend else {
            return Err(UNSUPPORTED);
        };
        self.desktop_lock(cancelled)?
            .capture(desktop, expected_epoch.as_deref(), &|| !aborted())
            .map_err(|error| self.desktop_failure(error, cancelled))
    }
}

fn capture_live(lease: &SessionLease, generation: Option<&AtomicBool>) -> bool {
    lease.live(Instant::now())
        && generation.is_none_or(|generation| generation.load(Ordering::Acquire))
}

fn timestamp(time: SystemTime) -> String {
    chrono::DateTime::<chrono::Utc>::from(time).to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

pub(super) fn visual_failure(error: VisualError) -> Failure {
    Failure(
        error.code(),
        "The native visual frame could not be returned.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::Config,
        desktop::DesktopSession,
        visual_store::{CoordinateSpace, ProtectedImage, Viewport},
    };
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use std::sync::mpsc;

    fn engine() -> Engine {
        Engine::new(Config::load(&[]).unwrap())
    }

    #[test]
    fn acknowledged_navigation_preserves_its_result_after_late_cancellation() {
        let engine = engine();
        let id = engine
            .insert(
                Backend::Desktop(DesktopSession::capture_fixture(Arc::new(AtomicBool::new(
                    true,
                )))),
                "revision-fixture".into(),
                Permit::reserve(&engine.reserved, engine.config.limits.max_sessions).unwrap(),
                &AtomicBool::new(false),
            )
            .unwrap();
        let reference = engine.session(&id).unwrap();
        let mut session = reference.lock().unwrap();
        session.semantic_ids.push("old-id".into());
        let cancelled = AtomicBool::new(true);
        assert_eq!(engine.check(&cancelled).unwrap_err().0, "E_CANCELLED");
        let applied =
            engine.finish_browser_interaction(&id, &mut session, Ok("acknowledged"), &cancelled);
        assert_eq!(applied.unwrap(), "acknowledged");
        assert_eq!(session.revision, 2);
        assert!(session.semantic_ids.is_empty());
    }

    #[test]
    fn queued_images_keep_bounded_slots_until_released() {
        let engine = engine();
        let (writer, output) = mpsc::sync_channel(64);
        for _ in 0..MAX_CAPTURE_REPLIES {
            writer
                .send(ToolReply {
                    value: Value::Null,
                    capture: Some(CapturePublication {
                        session_id: "fixture".into(),
                        frames: vec!["fixture".into()],
                        lease: Arc::new(SessionLease::new(Instant::now() + FRAME_TTL)),
                        generation: Some(Arc::new(AtomicBool::new(true))),
                        unpublished: None,
                        input_executed: false,
                        _budget: Permit::reserve(&engine.visual_outputs, MAX_CAPTURE_REPLIES)
                            .unwrap(),
                    }),
                })
                .unwrap_or_else(|_| panic!("test output channel closed"));
        }
        assert!(Permit::reserve(&engine.visual_outputs, MAX_CAPTURE_REPLIES).is_err());
        let writing = output.recv().unwrap();
        assert!(Permit::reserve(&engine.visual_outputs, MAX_CAPTURE_REPLIES).is_err());
        drop(writing);
        assert!(Permit::reserve(&engine.visual_outputs, MAX_CAPTURE_REPLIES).is_ok());
    }

    #[test]
    fn queued_pixels_fail_publication_when_their_desktop_generation_is_revoked() {
        let engine = engine();
        let generation = Arc::new(AtomicBool::new(true));
        let target = "fixture-window".to_owned();
        let session_id = engine
            .insert(
                Backend::Desktop(DesktopSession::capture_fixture(Arc::clone(&generation))),
                target.clone(),
                Permit::reserve(&engine.reserved, engine.config.limits.max_sessions).unwrap(),
                &AtomicBool::new(false),
            )
            .unwrap();
        let png = STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAAEElEQVR4nGP4z8AARAwQCgAf7gP9i18U1AAAAABJRU5ErkJggg==").unwrap();
        let frame_id = engine
            .visuals
            .record(
                VisualOwner {
                    session_id: session_id.clone(),
                    target_id: target,
                    revision: 1,
                },
                ProtectedImage {
                    png,
                    captured_at: "2026-11-28T22:00:00.000Z".into(),
                    coordinate_space: CoordinateSpace::ViewportCssPixels,
                    source_to_desktop: None,
                    surface_epoch: None,
                    input_token: None,
                    viewport: Viewport {
                        width: 2,
                        height: 2,
                        scroll_x: 0.0,
                        scroll_y: 0.0,
                        device_scale_factor: 1.0,
                    },
                    redacted: false,
                    redaction: None,
                },
                "2026-11-28T22:01:00.000Z".into(),
                || false,
            )
            .unwrap();
        let reference = engine.session(&session_id).unwrap();
        let executing = reference.lock().unwrap();
        let capture = CapturePublication {
            session_id,
            frames: vec![frame_id],
            lease: Arc::clone(&executing.lease),
            generation: Some(Arc::clone(&generation)),
            unpublished: Some(Arc::clone(&engine.visuals)),
            input_executed: false,
            _budget: Permit::reserve(&engine.visual_outputs, MAX_CAPTURE_REPLIES).unwrap(),
        };
        // A concurrently running tool still holds the session's execution lock.
        engine.validate_capture(&capture).unwrap();
        drop(executing);
        generation.store(false, Ordering::Release);
        engine
            .visuals
            .assert_retained(&capture.session_id, &capture.frames[0], None)
            .unwrap();
        assert_eq!(
            engine.validate_capture(&capture).unwrap_err().0,
            "E_TARGET_NOT_FOUND"
        );
        let session_id = capture.session_id.clone();
        let frame_id = capture.frames[0].clone();
        drop(capture);
        assert_eq!(
            engine.visuals.assert_retained(&session_id, &frame_id, None),
            Err(VisualError::Target)
        );
    }
}
