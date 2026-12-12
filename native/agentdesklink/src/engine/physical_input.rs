use super::{
    Backend, DENIED, Engine, Failure, INTERNAL, INVALID, LIMIT, Permit, STALE, Session, TARGET,
    ToolReply, UNSUPPORTED, WRITE_UNCERTAIN,
    capture::{MAX_CAPTURE_REPLIES, visual_failure},
    content, decode, non_null_optional,
};
use crate::{
    config::ActionLabels,
    desktop::input::{
        ExpectedTarget, GestureRequest, InputAction, InputPoint, handle, payload_valid,
    },
    privacy::contains_private_text_with,
    visual_store::{Crop, ViewOptions, VisualMetadata, VisualObservation},
};
use adl_engine_core::{
    action_classifier::{ActionFacts, ActionKind, classify},
    input_proofs::{self, Store},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};
use uuid::Uuid;

const FRAME_MAX_AGE: Duration = Duration::from_secs(5);
const PRIVATE: Failure = Failure(
    "E_PRIVACY_BLOCKED",
    "The exact input target or value is protected.",
);
const GESTURE_APPROVAL: Failure = Failure(
    "E_APPROVAL_REQUIRED",
    "The gesture surface and kind require explicit configuration.",
);

pub(super) struct SessionInput {
    pub(super) latest_frame: Option<String>,
    proofs: Store,
}

impl SessionInput {
    pub(super) fn new() -> Self {
        Self {
            latest_frame: None,
            proofs: Store::new(1).expect("one proof per session"),
        }
    }

    pub(super) fn invalidate(&mut self) {
        self.latest_frame = None;
        self.proofs.clear();
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Prepare {
    session_id: String,
    frame_id: String,
    expected_revision: u64,
    action: InputAction,
    point: InputPoint,
    #[serde(default, deserialize_with = "non_null_optional")]
    expected_target: Option<ExpectedTarget>,
    #[serde(default)]
    include_image: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Commit {
    session_id: String,
    confirmation_id: String,
    #[serde(default, deserialize_with = "non_null_optional")]
    value: Option<String>,
}

impl Engine {
    pub(super) fn prepare_input_tool(&self, args: Value, cancelled: &AtomicBool) -> ToolReply {
        self.prepare_physical(decode(args), cancelled)
            .unwrap_or_else(|error| content(Err(error)).into())
    }

    fn prepare_physical(
        &self,
        request: Result<Prepare, Failure>,
        cancelled: &AtomicBool,
    ) -> Result<ToolReply, Failure> {
        self.check(cancelled)?;
        let request = request?;
        if !handle(&request.frame_id, 100)
            || !request.point.valid()
            || !(1..=super::MAX_SAFE_REVISION).contains(&request.expected_revision)
            || request
                .expected_target
                .as_ref()
                .is_some_and(|target| !target.valid())
        {
            return Err(INVALID);
        }
        let budget = request
            .include_image
            .then(|| Permit::reserve(&self.visual_outputs, MAX_CAPTURE_REPLIES))
            .transpose()?;
        let reference = self.session(&request.session_id)?;
        let mut session = self.lock(&reference, cancelled)?;
        if session.physical.is_none() {
            return Err(UNSUPPORTED);
        }
        let frame = self.physical_frame(
            &session,
            &request.session_id,
            &request.frame_id,
            request.expected_revision,
            request.point,
        )?;
        session.physical.as_mut().ok_or(UNSUPPORTED)?.proofs.clear();
        self.refresh_desktop(&mut session, cancelled)?;
        let frame = self.check_physical_frame(&session, frame, request.point)?;
        let Backend::Desktop(desktop) = &session.backend else {
            return Err(UNSUPPORTED);
        };
        let mut backend = self.desktop_lock(cancelled)?;
        self.check_input_live(&session, cancelled)?;
        self.visuals
            .assert_retained(&request.session_id, &request.frame_id, Some(FRAME_MAX_AGE))
            .map_err(visual_failure)?;
        let started_at = self.input_time();
        let prepared = backend
            .prepare_input(
                desktop,
                frame.input_token.as_deref().ok_or(STALE)?,
                request.point,
                request.action,
                request.expected_target.as_ref(),
                &|| self.check_input_live(&session, cancelled).is_ok(),
            )
            .map_err(|error| self.desktop_failure(error, cancelled));
        drop(backend);
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                return Err(self.finish_interrupted_input(
                    &request.session_id,
                    &mut session,
                    error,
                ));
            }
        };
        permit_target(
            &prepared.target.role,
            &prepared.target.name,
            &self.config.action_labels,
        )?;
        let result = (|| {
            self.refresh_desktop(&mut session, cancelled)?;
            if request.expected_revision != session.revision {
                return Err(STALE);
            }
            let image = if let Some(budget) = budget {
                let fresh = self.capture_new_frame(
                    &request.session_id,
                    &mut session,
                    ViewOptions {
                        max_dimension: Some(64),
                        max_pixels: Some(4096),
                        region: None,
                    },
                    cancelled,
                    || self.check(cancelled).is_err(),
                )?;
                let publication = self.input_publication(&session, &fresh.metadata, budget, false);
                if fresh.metadata.surface_epoch != frame.surface_epoch {
                    return Err(STALE);
                }
                let region = focus_crop(&fresh.metadata, request.point);
                let image = self
                    .visuals
                    .view(
                        &request.session_id,
                        &fresh.metadata.frame_id,
                        ViewOptions {
                            region: Some(region),
                            max_dimension: Some(256),
                            max_pixels: Some(49_152),
                        },
                        || self.check(cancelled).is_err(),
                    )
                    .map_err(visual_failure)?;
                Some((image, publication))
            } else {
                None
            };
            let mut metadata = serde_json::to_value(&prepared).map_err(|_| INTERNAL)?;
            let revision = session.revision;
            let ticket = session
                .physical
                .as_mut()
                .ok_or(UNSUPPORTED)?
                .proofs
                .issue(
                    input_proofs::Request {
                        session_id: request.session_id.as_str().into(),
                        native_id: prepared.confirmation_id.into(),
                        action: prepared.action,
                        revision,
                        target: input_proofs::Target {
                            role: prepared.target.role.into(),
                            name: prepared.target.name.into(),
                        },
                        ttl_ms: prepared.expires_in_ms,
                        started_at,
                    },
                    || self.input_time(),
                    || format!("c_{}", Uuid::new_v4()),
                )
                .map_err(proof_failure)?;
            metadata["ok"] = json!(true);
            metadata["session_id"] = json!(request.session_id);
            metadata["revision"] = json!(session.revision);
            metadata["confirmation_id"] = json!(ticket.confirmation_id);
            metadata["expires_in_ms"] = json!(ticket.expires_in_ms);
            self.check_input_live(&session, cancelled)?;
            if let Some((image, publication)) = image {
                self.validate_capture(&publication)?;
                metadata["image"] = serde_json::to_value(&image.metadata).map_err(|_| INTERNAL)?;
                render_input_image(metadata, image, publication)
            } else {
                Ok(content(Ok(metadata)).into())
            }
        })();
        result.map_err(|error| {
            self.finish_interrupted_input(&request.session_id, &mut session, error)
        })
    }

    pub(super) fn commit_input_tool(&self, args: Value, cancelled: &AtomicBool) -> ToolReply {
        self.commit_physical(decode(args), cancelled)
            .unwrap_or_else(|error| content(Err(error)).into())
    }

    fn commit_physical(
        &self,
        request: Result<Commit, Failure>,
        cancelled: &AtomicBool,
    ) -> Result<ToolReply, Failure> {
        self.check(cancelled)?;
        let request = request?;
        if !handle(&request.confirmation_id, 128) {
            return Err(INVALID);
        }
        let budget = Permit::reserve(&self.visual_outputs, MAX_CAPTURE_REPLIES)?;
        let reference = self.session(&request.session_id)?;
        let mut session = self.lock(&reference, cancelled)?;
        let proof = session
            .physical
            .as_mut()
            .ok_or(UNSUPPORTED)?
            .proofs
            .consume(
                &request.session_id.as_str().into(),
                &request.confirmation_id.into(),
                || self.input_time(),
            )
            .map_err(proof_failure)?;
        if !payload_valid(proof.action, request.value.as_deref()) {
            return Err(INVALID);
        }
        if request
            .value
            .as_deref()
            .is_some_and(|value| contains_private_text_with(value, self.config.allow_personal_data))
        {
            return Err(PRIVATE);
        }
        self.refresh_desktop(&mut session, cancelled)?;
        if session.revision != proof.revision || self.input_time() >= proof.expires_at_ms {
            return Err(STALE);
        }
        let Backend::Desktop(desktop) = &session.backend else {
            return Err(UNSUPPORTED);
        };
        let native_id = proof.native_id.to_utf8().map_err(|_| INTERNAL)?;
        let mut backend = self.desktop_lock(cancelled)?;
        self.check_input_live(&session, cancelled)?;
        if self.input_time() >= proof.expires_at_ms {
            return Err(STALE);
        }
        let executed = backend
            .commit_input(
                desktop,
                proof.action,
                &native_id,
                request.value.as_deref(),
                &|| self.check_input_live(&session, cancelled).is_ok(),
            )
            .map_err(|error| self.desktop_failure(error, cancelled));
        drop(backend);
        let executed = match executed {
            Ok(executed) => executed,
            Err(error) => {
                return Err(self.finish_interrupted_input(
                    &request.session_id,
                    &mut session,
                    error,
                ));
            }
        };
        self.capture_input_result(
            &request.session_id,
            &mut session,
            ("input", executed),
            budget,
            cancelled,
        )
    }

    pub(super) fn gesture_tool(&self, args: Value, cancelled: &AtomicBool) -> ToolReply {
        if let Some(reply) = self.browser_gesture_tool(&args, cancelled) {
            return reply;
        }
        self.gesture_physical(decode(args), cancelled)
            .unwrap_or_else(|error| content(Err(error)).into())
    }

    fn gesture_physical(
        &self,
        request: Result<GestureRequest, Failure>,
        cancelled: &AtomicBool,
    ) -> Result<ToolReply, Failure> {
        self.check(cancelled)?;
        let request = request?;
        if !request.valid() {
            return Err(INVALID);
        }
        let budget = Permit::reserve(&self.visual_outputs, MAX_CAPTURE_REPLIES)?;
        let reference = self.session(&request.session_id)?;
        let mut session = self.lock(&reference, cancelled)?;
        if session.physical.is_none() {
            return Err(UNSUPPORTED);
        }
        let first = request.points[0].position();
        let frame = self.physical_frame(
            &session,
            &request.session_id,
            &request.frame_id,
            request.expected_revision,
            first,
        )?;
        let snapshot = self.refresh_desktop(&mut session, cancelled)?;
        let frame = self.check_physical_frame(&session, frame, first)?;
        session.physical.as_mut().ok_or(UNSUPPORTED)?.proofs.clear();
        let Backend::Desktop(desktop) = &session.backend else {
            return Err(UNSUPPORTED);
        };
        let mut backend = self.desktop_lock(cancelled)?;
        self.check_input_live(&session, cancelled)?;
        self.visuals
            .assert_retained(&request.session_id, &request.frame_id, Some(FRAME_MAX_AGE))
            .map_err(visual_failure)?;
        let executed = backend
            .gesture(desktop, &frame, snapshot.revision, &request, &|| {
                self.check_input_live(&session, cancelled).is_ok()
            })
            .map_err(|error| match error.code {
                "E_APPROVAL_REQUIRED" => GESTURE_APPROVAL,
                _ => self.desktop_failure(error, cancelled),
            });
        drop(backend);
        let executed = executed.map_err(|error| {
            self.finish_interrupted_input(&request.session_id, &mut session, error)
        })?;
        self.capture_input_result(
            &request.session_id,
            &mut session,
            ("gesture", executed),
            budget,
            cancelled,
        )
    }

    pub(super) fn capture_input_result(
        &self,
        session_id: &str,
        session: &mut Session,
        execution: (&str, impl serde::Serialize),
        budget: Permit,
        cancelled: &AtomicBool,
    ) -> Result<ToolReply, Failure> {
        let output = (|| {
            self.advance_physical(session)?;
            let image = self.capture_new_frame(
                session_id,
                session,
                ViewOptions::default(),
                cancelled,
                || self.check(cancelled).is_err(),
            )?;
            let publication = self.input_publication(session, &image.metadata, budget, true);
            let mut metadata = serde_json::to_value(&image.metadata).map_err(|_| INTERNAL)?;
            metadata[execution.0] = serde_json::to_value(execution.1).map_err(|_| INTERNAL)?;
            self.validate_capture(&publication)?;
            render_input_image(metadata, image, publication)
        })();
        output.map_err(|_| self.finish_interrupted_input(session_id, session, WRITE_UNCERTAIN))
    }

    fn physical_frame(
        &self,
        session: &Session,
        id: &str,
        frame_id: &str,
        revision: u64,
        point: InputPoint,
    ) -> Result<VisualMetadata, Failure> {
        let frame = self
            .visuals
            .input_reference(id, frame_id, FRAME_MAX_AGE)
            .map_err(visual_failure)?;
        if frame.revision != revision {
            return Err(STALE);
        }
        self.check_physical_frame(session, frame, point)
    }

    fn check_physical_frame(
        &self,
        session: &Session,
        frame: VisualMetadata,
        point: InputPoint,
    ) -> Result<VisualMetadata, Failure> {
        if session
            .physical
            .as_ref()
            .and_then(|physical| physical.latest_frame.as_deref())
            != Some(frame.frame_id.as_str())
            || session.revision != frame.revision
            || session.target != frame.target_id
            || frame.surface_epoch.is_none()
            || frame.input_token.is_none()
            || !point.within(frame.source.width, frame.source.height)
        {
            return Err(STALE);
        }
        self.visuals
            .assert_retained(&frame.session_id, &frame.frame_id, Some(FRAME_MAX_AGE))
            .map_err(visual_failure)?;
        Ok(frame)
    }

    fn advance_physical(&self, session: &mut Session) -> Result<(), Failure> {
        session.revision = session
            .revision
            .checked_add(1)
            .filter(|revision| *revision <= super::MAX_SAFE_REVISION)
            .ok_or(LIMIT)?;
        session.backend_revision = None;
        session.semantic_ids.clear();
        self.invalidate_pending(session, STALE);
        Ok(())
    }

    fn finish_interrupted_input(&self, id: &str, session: &mut Session, error: Failure) -> Failure {
        if matches!(error.0, "E_WRITE_UNCERTAIN" | "E_CANCELLED" | "E_TIMEOUT") {
            session.lease.revoke();
            self.invalidate_pending(session, STALE);
            self.visuals.drop_session(id);
            WRITE_UNCERTAIN
        } else {
            error
        }
    }

    fn input_time(&self) -> f64 {
        self.input_clock.elapsed().as_secs_f64() * 1000.0
    }

    fn check_input_live(&self, session: &Session, cancelled: &AtomicBool) -> Result<(), Failure> {
        self.check(cancelled)?;
        if !session.live(Instant::now()) {
            return Err(TARGET);
        }
        Ok(())
    }
}

fn permit_target(role: &str, name: &str, lists: &ActionLabels) -> Result<(), Failure> {
    if contains_private_text_with(name, lists.allow_personal)
        || contains_private_text_with(role, lists.allow_personal)
    {
        return Err(PRIVATE);
    }
    if lists.unrestricted {
        return Ok(());
    }
    if [role, name].into_iter().any(|label| {
        classify(
            &ActionFacts {
                tag: "button".into(),
                input_type: String::new(),
                name: label.into(),
                submitter_name: String::new(),
                search_form: false,
                link: None,
                dialog: None,
            },
            ActionKind::Click,
            lists,
        )
        .consequential
    }) {
        return Err(DENIED);
    }
    Ok(())
}

fn proof_failure(error: input_proofs::Error) -> Failure {
    match error {
        input_proofs::Error::InvalidArgument => INVALID,
        input_proofs::Error::TargetNotFound => TARGET,
        input_proofs::Error::StaleState => STALE,
        input_proofs::Error::ResourceLimit => LIMIT,
    }
}

fn focus_crop(frame: &VisualMetadata, point: InputPoint) -> Crop {
    let width = frame.source.width.min(256);
    let height = frame.source.height.min(192);
    let offset = |coordinate: f64, size: u32, total: u32| {
        (coordinate - f64::from(size) / 2.0)
            .floor()
            .clamp(0.0, f64::from(total - size)) as u32
    };
    Crop {
        x: offset(point.x, width, frame.source.width),
        y: offset(point.y, height, frame.source.height),
        width,
        height,
    }
}

fn render_input_image(
    metadata: Value,
    image: VisualObservation,
    capture: super::CapturePublication,
) -> Result<ToolReply, Failure> {
    let value = adl_mcp_protocol::engine::render_image(&metadata.to_string(), &image.png);
    if value["isError"] == true {
        return Err(LIMIT);
    }
    Ok(ToolReply {
        value,
        capture: Some(capture),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Config, desktop::DesktopSession};
    use std::sync::Arc;

    #[test]
    fn expired_session_blocks_physical_input_while_its_proof_is_still_live() {
        let engine = Engine::new(Config::load(&[]).unwrap());
        let cancelled = AtomicBool::new(false);
        let permit = Permit::reserve(&engine.reserved, engine.config.limits.max_sessions).unwrap();
        let id = engine
            .insert(
                Backend::Desktop(DesktopSession::capture_fixture(Arc::new(AtomicBool::new(
                    true,
                )))),
                "fixture-window".into(),
                permit,
                &cancelled,
            )
            .unwrap();
        let reference = engine.session(&id).unwrap();
        let mut session = reference.lock().unwrap();
        let mut physical = SessionInput::new();
        let started_at = engine.input_time();
        let ticket = physical
            .proofs
            .issue(
                input_proofs::Request {
                    session_id: id.as_str().into(),
                    native_id: "confirmed-exact".into(),
                    action: InputAction::Click,
                    revision: session.revision,
                    target: input_proofs::Target {
                        role: "button".into(),
                        name: "Fixture".into(),
                    },
                    ttl_ms: 30_000,
                    started_at,
                },
                || engine.input_time(),
                || "c_fixture".into(),
            )
            .unwrap();
        assert!(engine.check_input_live(&session, &cancelled).is_ok());
        session.lease.renew(Instant::now());
        let proof = physical
            .proofs
            .consume(&id.into(), &ticket.confirmation_id.into(), || {
                engine.input_time()
            })
            .unwrap();
        assert!(proof.expires_at_ms > engine.input_time());
        assert_eq!(
            engine.check_input_live(&session, &cancelled).unwrap_err().0,
            TARGET.0
        );
        session.physical = Some(physical);
        assert_eq!(
            engine
                .finish_interrupted_input("fixture", &mut session, WRITE_UNCERTAIN)
                .0,
            WRITE_UNCERTAIN.0
        );
        assert!(!session.live(Instant::now()));
    }
}
