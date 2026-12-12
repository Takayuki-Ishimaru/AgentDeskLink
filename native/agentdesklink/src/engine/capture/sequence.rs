use super::{Failure, ViewOptions, VisualObservation, non_null_optional};
use crate::engine::{INTERNAL, INVALID, LIMIT, STALE};
use crate::visual_store::VisualMetadata;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

pub(super) const TIME_LIMIT: Duration = Duration::from_secs(30);
const MAX_SPAN_MS: u64 = 6_000;
const MAX_BYTES: usize = 6 * 1024 * 1024;
const CHECK_INTERVAL: Duration = Duration::from_millis(20);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    pub(super) session_id: String,
    #[serde(default, deserialize_with = "non_null_optional")]
    frame_count: Option<u32>,
    #[serde(default, deserialize_with = "non_null_optional")]
    interval_ms: Option<u64>,
    #[serde(default, deserialize_with = "non_null_optional")]
    max_dimension: Option<u32>,
    #[serde(default, deserialize_with = "non_null_optional")]
    max_pixels: Option<u32>,
}

pub(super) struct Limits {
    count: u32,
    interval: Duration,
    view: ViewOptions,
}

impl Request {
    pub(super) fn limits(&self) -> Result<Limits, Failure> {
        let count = self.frame_count.unwrap_or(8);
        let interval_ms = self.interval_ms.unwrap_or(250);
        let max_dimension = self.max_dimension.unwrap_or(512);
        let max_pixels = self.max_pixels.unwrap_or(262_144);
        if !(1..=100).contains(&self.session_id.len())
            || !(2..=16).contains(&count)
            || !(50..=2_000).contains(&interval_ms)
            || u64::from(count - 1) * interval_ms > MAX_SPAN_MS
            || !(64..=1_024).contains(&max_dimension)
            || !(4_096..=1_048_576).contains(&max_pixels)
        {
            return Err(INVALID);
        }
        Ok(Limits {
            count,
            interval: Duration::from_millis(interval_ms),
            view: ViewOptions {
                region: None,
                max_dimension: Some(max_dimension),
                max_pixels: Some(max_pixels),
            },
        })
    }
}

struct Sample {
    observation: VisualObservation,
    elapsed_ms: f64,
}

pub(super) struct Recording {
    samples: Vec<Sample>,
    requested_interval_ms: u64,
    elapsed_ms: f64,
}

#[derive(Serialize)]
struct Frame<'a> {
    #[serde(flatten)]
    metadata: &'a VisualMetadata,
    elapsed_ms: f64,
}

#[derive(Serialize)]
struct Metadata<'a> {
    ok: bool,
    sequence_id: String,
    session_id: &'a str,
    target_id: &'a str,
    encoding: &'static str,
    audio: bool,
    requested_interval_ms: u64,
    elapsed_ms: f64,
    sampling: &'static str,
    frames: Vec<Frame<'a>>,
}

impl Recording {
    pub(super) fn metadata(&self) -> Result<String, Failure> {
        let first = &self.samples.first().ok_or(INTERNAL)?.observation.metadata;
        serde_json::to_string(&Metadata {
            ok: true,
            sequence_id: format!("q_{}", Uuid::new_v4()),
            session_id: &first.session_id,
            target_id: &first.target_id,
            encoding: "timestamped_png_sequence",
            audio: false,
            requested_interval_ms: self.requested_interval_ms,
            elapsed_ms: self.elapsed_ms,
            sampling: "discrete_frames_unsampled_intervals",
            frames: self
                .samples
                .iter()
                .map(|sample| Frame {
                    metadata: &sample.observation.metadata,
                    elapsed_ms: sample.elapsed_ms,
                })
                .collect(),
        })
        .map_err(|_| INTERNAL)
    }

    pub(super) fn pngs(&self) -> Vec<&[u8]> {
        self.samples
            .iter()
            .map(|sample| sample.observation.png.as_slice())
            .collect()
    }
}

pub(super) fn sample(
    limits: Limits,
    checkpoint: impl Fn() -> Result<(), Failure>,
    mut capture: impl FnMut(ViewOptions) -> Result<VisualObservation, Failure>,
) -> Result<Recording, Failure> {
    let start = Instant::now();
    let mut samples: Vec<Sample> = Vec::with_capacity(limits.count as usize);
    let mut ids = BTreeSet::new();
    let mut bytes = 0;
    for index in 0..limits.count {
        let next = start + limits.interval * index;
        loop {
            checkpoint()?;
            let delay = next.saturating_duration_since(Instant::now());
            if delay.is_zero() {
                break;
            }
            thread::sleep(delay.min(CHECK_INTERVAL));
        }
        let observation = capture(limits.view);
        checkpoint()?;
        let observation = observation?;
        let metadata = &observation.metadata;
        if !metadata.ok {
            return Err(INTERNAL);
        }
        if !ids.insert(metadata.frame_id.clone())
            || samples.first().is_some_and(|first| {
                let first = &first.observation.metadata;
                metadata.session_id != first.session_id || metadata.target_id != first.target_id
            })
        {
            return Err(STALE);
        }
        bytes += observation.png.len();
        if bytes > MAX_BYTES {
            return Err(LIMIT);
        }
        samples.push(Sample {
            observation,
            elapsed_ms: millis(start.elapsed()),
        });
    }
    Ok(Recording {
        samples,
        requested_interval_ms: limits.interval.as_millis() as u64,
        elapsed_ms: millis(start.elapsed()),
    })
}

fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1_000.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        engine::{CANCELLED, TIMEOUT},
        visual_store::{CoordinateSpace, Crop, Size, ViewOutput, Viewport},
    };
    use serde_json::{Value, json};
    use std::cell::Cell;

    fn request(value: Value) -> Result<Limits, Failure> {
        serde_json::from_value::<Request>(value)
            .map_err(|_| INVALID)?
            .limits()
    }

    fn limits() -> Limits {
        request(json!({"session_id":"frame-session","frame_count":2,"interval_ms":50})).unwrap()
    }

    fn observation(id: &str, target: &str, png: Vec<u8>) -> VisualObservation {
        VisualObservation {
            metadata: VisualMetadata {
                ok: true,
                frame_id: id.to_owned(),
                session_id: "frame-session".into(),
                target_id: target.to_owned(),
                revision: 2,
                captured_at: "2026-11-28T22:00:00.000Z".into(),
                expires_at: "2026-11-28T22:01:00.000Z".into(),
                media_type: "image/png",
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
                source: Size {
                    width: 2,
                    height: 2,
                },
                region: Crop {
                    x: 0,
                    y: 0,
                    width: 2,
                    height: 2,
                },
                output: ViewOutput {
                    width: 2,
                    height: 2,
                    source_pixels_per_output_x: 1.0,
                    source_pixels_per_output_y: 1.0,
                },
                redacted: false,
                redaction: None,
                estimated_patch_tokens: 1,
                token_estimate_basis: "fixture",
            },
            png,
        }
    }

    #[test]
    fn requests_enforce_exact_sequence_bounds() {
        let defaults = request(json!({"session_id":"session"})).unwrap();
        assert_eq!(defaults.count, 8);
        assert_eq!(defaults.interval, Duration::from_millis(250));
        assert_eq!(defaults.view.max_dimension, Some(512));
        assert_eq!(defaults.view.max_pixels, Some(262_144));
        assert!(
            request(json!({"session_id":"session","frame_count":4,"interval_ms":2000})).is_ok()
        );
        for invalid in [
            json!({"session_id":"session","frame_count":null}),
            json!({"session_id":"session","frame_count":1}),
            json!({"session_id":"session","frame_count":17}),
            json!({"session_id":"session","interval_ms":49}),
            json!({"session_id":"session","interval_ms":2001}),
            json!({"session_id":"session","frame_count":5,"interval_ms":2000}),
            json!({"session_id":"session","max_dimension":1025}),
            json!({"session_id":"session","max_pixels":1048577}),
            json!({"session_id":"session","region":{}}),
        ] {
            assert_eq!(request(invalid).err().unwrap().0, INVALID.0);
        }
    }

    #[test]
    fn records_chronological_metadata_and_png_order() {
        let mut count = 0;
        let recording = sample(
            limits(),
            || Ok(()),
            |view| {
                assert!(view.region.is_none());
                assert_eq!(view.max_dimension, Some(512));
                count += 1;
                Ok(observation(&format!("f_{count}"), "target", vec![count]))
            },
        )
        .unwrap();
        assert_eq!(recording.pngs(), vec![&[1_u8][..], &[2_u8][..]]);
        let metadata: Value = serde_json::from_str(&recording.metadata().unwrap()).unwrap();
        assert_eq!(metadata["encoding"], "timestamped_png_sequence");
        assert_eq!(metadata["requested_interval_ms"], 50);
        assert_eq!(metadata["audio"], false);
        assert_eq!(metadata["frames"][0]["frame_id"], "f_1");
        assert_eq!(metadata["frames"][1]["frame_id"], "f_2");
        assert!(metadata["frames"][1]["elapsed_ms"].as_f64().unwrap() >= 50.0);
        assert!(
            metadata["elapsed_ms"].as_f64().unwrap()
                >= metadata["frames"][1]["elapsed_ms"].as_f64().unwrap()
        );
    }

    #[test]
    fn cancellation_and_deadline_withhold_every_frame() {
        let captures = Cell::new(0);
        let error = sample(
            limits(),
            || {
                if captures.get() > 0 {
                    Err(CANCELLED)
                } else {
                    Ok(())
                }
            },
            |_| {
                captures.set(captures.get() + 1);
                Ok(observation("f_first", "target", vec![1]))
            },
        )
        .err()
        .unwrap();
        assert_eq!(error.0, CANCELLED.0);
        assert_eq!(captures.get(), 1);
        let error = sample(
            limits(),
            || Err(TIMEOUT),
            |_| panic!("timed-out sampling began"),
        )
        .err()
        .unwrap();
        assert_eq!(error.0, TIMEOUT.0);
    }

    #[test]
    fn rejects_cross_target_reused_frame_and_large_combined_output() {
        for incompatible in ["same_id", "different_target", "byte_limit"] {
            let mut count = 0;
            let error = sample(
                limits(),
                || Ok(()),
                |_| {
                    count += 1;
                    let id = if count == 1 || incompatible == "same_id" {
                        "f_a"
                    } else {
                        "f_b"
                    };
                    let target = if count == 2 && incompatible == "different_target" {
                        "other"
                    } else {
                        "target"
                    };
                    let size = if incompatible == "byte_limit" {
                        MAX_BYTES / 2 + 1
                    } else {
                        1
                    };
                    Ok(observation(id, target, vec![0; size]))
                },
            )
            .err()
            .unwrap();
            assert_eq!(
                error.0,
                if incompatible == "byte_limit" {
                    LIMIT.0
                } else {
                    STALE.0
                }
            );
        }
    }
}
