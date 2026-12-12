use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use adl_visual_codec::{CodecError, Region, Transform, transform_png};
use base64::Engine;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::snapshot::{Attributes, Tree, string, style_hidden};
use crate::{Chromium, DriverError as Error, OPERATION, Result, check};

mod selectors;
use selectors::SelectedMasks;
pub use selectors::valid_mask_selector;

const CLEANUP: AtomicBool = AtomicBool::new(false);
const MAX_DIMENSION: u32 = 4096;
const MAX_PIXELS: u32 = 4_194_304;
const MAX_NODES: usize = 10_000;
const MAX_MASKS: usize = 64;
const MAX_TEXT: usize = 4 * 1024 * 1024;
const MAX_ENCODED_PNG: usize = 6 * 1024 * 1024;
const MAX_COORDINATE: f64 = 10_000_000.;

const STYLES: &[&str] = &[
    "display",
    "visibility",
    "opacity",
    "content-visibility",
    "background-image",
    "border-image-source",
    "mask-image",
    "content",
    "filter",
    "backdrop-filter",
    "text-shadow",
    "box-shadow",
    "outline-style",
    "transform",
    "mix-blend-mode",
    "-webkit-box-reflect",
    "list-style-image",
    "font-size",
    "border-image-outset",
    "perspective",
    "rotate",
    "scale",
    "translate",
    "offset-path",
    "text-emphasis-style",
    "-webkit-text-stroke-width",
];

pub struct BrowserCapture {
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub scroll_x: f64,
    pub scroll_y: f64,
    pub mask_count: usize,
}

#[derive(Clone, Copy, PartialEq)]
struct Viewport {
    width: u32,
    height: u32,
    x: f64,
    y: f64,
}

impl Viewport {
    fn read(metrics: &Value) -> Result<Self> {
        let view = &metrics["cssVisualViewport"];
        if view["scale"].as_f64() != Some(1.)
            || view["offsetX"].as_f64() != Some(0.)
            || view["offsetY"].as_f64() != Some(0.)
            || view
                .get("zoom")
                .is_some_and(|zoom| zoom.as_f64() != Some(1.))
        {
            return Err(Error::Denied);
        }
        let dimension = |name: &str| {
            view[name]
                .as_f64()
                .filter(|n| n.fract() == 0. && (1.0..=f64::from(MAX_DIMENSION)).contains(n))
                .map(|n| n as u32)
                .ok_or(Error::Limit)
        };
        let width = dimension("clientWidth")?;
        let height = dimension("clientHeight")?;
        if width * height > MAX_PIXELS {
            return Err(Error::Limit);
        }
        let coordinate = |name: &str| {
            view[name]
                .as_f64()
                .filter(|n| n.abs() <= MAX_COORDINATE)
                .ok_or(Error::Denied)
        };
        Ok(Self {
            width,
            height,
            x: coordinate("pageX")?,
            y: coordinate("pageY")?,
        })
    }

    fn all(self) -> Region {
        Region {
            x: 0,
            y: 0,
            width: self.width,
            height: self.height,
        }
    }

    fn project(self, rect: [f64; 4], padding: f64) -> Option<Region> {
        let [x, y, w, h] = rect;
        let left = (x - self.x - padding)
            .floor()
            .clamp(0., f64::from(self.width)) as u32;
        let top = (y - self.y - padding)
            .floor()
            .clamp(0., f64::from(self.height)) as u32;
        let right = (x + w - self.x + padding)
            .ceil()
            .clamp(0., f64::from(self.width)) as u32;
        let bottom = (y + h - self.y + padding)
            .ceil()
            .clamp(0., f64::from(self.height)) as u32;
        (left < right && top < bottom).then(|| Region {
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
        })
    }
}

#[derive(Default)]
struct Freeze {
    scripts: bool,
    animation: bool,
    previous_rate: Option<f64>,
}

impl Chromium {
    /// Capture a CSS-pixel viewport and return only the privacy-protected PNG.
    pub fn capture_masked_with_guard(
        &mut self,
        private_text: &impl Fn(&str) -> bool,
        cancel: &AtomicBool,
        can_publish: &impl Fn() -> bool,
    ) -> Result<BrowserCapture> {
        self.capture_masked_selectors_with_guard(&[], private_text, cancel, can_publish)
    }

    pub fn capture_masked_selectors_with_guard(
        &mut self,
        selectors: &[String],
        private_text: &impl Fn(&str) -> bool,
        cancel: &AtomicBool,
        can_publish: &impl Fn() -> bool,
    ) -> Result<BrowserCapture> {
        if selectors.len() > MAX_MASKS
            || !selectors
                .iter()
                .all(|selector| valid_mask_selector(selector))
        {
            return Err(Error::Denied);
        }
        let until = Instant::now() + OPERATION;
        check(until, cancel)?;
        if !can_publish() {
            return Err(Error::Cancelled);
        }
        let url = self.current.as_ref().ok_or(Error::Browser)?.0.clone();
        let mut freeze = Freeze::default();
        let javascript = self.active.as_ref().is_some_and(|active| active.javascript);
        let previous_block = self
            .active
            .as_mut()
            .map(|active| active.replace_resource_read_block(true));
        let captured: Result<_> = (|| {
            self.freeze_capture(javascript, &mut freeze, until, cancel)?;
            let image = self.capture_frozen(&url, selectors, private_text, until, cancel)?;
            check(until, cancel)?;
            Ok(image)
        })();
        if self.restore_capture(&freeze).is_err() {
            self.close();
            return Err(Error::Browser);
        }
        if let Some((active, previous)) = self.active.as_mut().zip(previous_block) {
            active.replace_resource_read_block(previous);
        }
        let image = captured?;
        check(until, cancel)?;
        if !can_publish() {
            return Err(Error::Cancelled);
        }
        Ok(image)
    }

    fn freeze_capture(
        &mut self,
        javascript: bool,
        freeze: &mut Freeze,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<()> {
        if javascript {
            freeze.scripts = true;
            self.command(
                "Emulation.setScriptExecutionDisabled",
                json!({"value":true}),
                until,
                cancel,
            )?;
        }
        freeze.animation = true;
        self.command("Animation.enable", json!({}), until, cancel)?;
        let reply = self.command("Animation.getPlaybackRate", json!({}), until, cancel)?;
        let previous = reply["playbackRate"]
            .as_f64()
            .filter(|rate| rate.is_finite())
            .ok_or(Error::Denied)?;
        if previous != 0. {
            freeze.previous_rate = Some(previous);
            self.command(
                "Animation.setPlaybackRate",
                json!({"playbackRate":0}),
                until,
                cancel,
            )?;
        }
        Ok(())
    }

    fn restore_capture(&mut self, freeze: &Freeze) -> Result<()> {
        let until = Instant::now() + Duration::from_millis(750);
        if let Some(rate) = freeze.previous_rate {
            self.command(
                "Animation.setPlaybackRate",
                json!({"playbackRate":rate}),
                until,
                &CLEANUP,
            )?;
        }
        if freeze.animation {
            self.command("Animation.disable", json!({}), until, &CLEANUP)?;
        }
        if freeze.scripts {
            self.command(
                "Emulation.setScriptExecutionDisabled",
                json!({"value":false}),
                until,
                &CLEANUP,
            )?;
        }
        Ok(())
    }

    fn capture_frozen(
        &mut self,
        url: &str,
        selectors: &[String],
        private_text: &impl Fn(&str) -> bool,
        until: Instant,
        cancel: &AtomicBool,
    ) -> Result<BrowserCapture> {
        let loader = self.live_dom_loader_with_frames(url, false, until, cancel)?;
        let viewport =
            Viewport::read(&self.command("Page.getLayoutMetrics", json!({}), until, cancel)?)?;
        let snapshot = self.visual_dom(until, cancel)?;
        let selected = self.selected_masks(selectors, until, cancel)?;
        let masks = get_masks(
            &snapshot,
            url,
            &self.frame,
            viewport,
            &selected,
            private_text,
            until,
            cancel,
        )?;
        check(until, cancel)?;
        let screenshot = self.command("Page.captureScreenshot",json!({
            "format":"png","fromSurface":true,"captureBeyondViewport":false,
            "clip":{"x":viewport.x,"y":viewport.y,"width":viewport.width,"height":viewport.height,"scale":1}
        }),until,cancel)?;
        let data = screenshot["data"].as_str().ok_or(Error::Denied)?;
        if data.len() > MAX_ENCODED_PNG {
            return Err(Error::Limit);
        }
        if Viewport::read(&self.command("Page.getLayoutMetrics", json!({}), until, cancel)?)?
            != viewport
            || self.visual_dom(until, cancel)? != snapshot
            || self.selected_masks(selectors, until, cancel)? != selected
            || self.live_dom_loader_with_frames(url, false, until, cancel)? != loader
        {
            return Err(Error::Denied);
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|_| Error::Denied)?;
        let png = transform_png(
            &bytes,
            viewport.width,
            viewport.height,
            Transform::Mask(&masks),
        )
        .map_err(|error| match error {
            CodecError::Limit => Error::Limit,
            CodecError::Invalid | CodecError::Processing => Error::Denied,
        })?;
        Ok(BrowserCapture {
            png,
            width: viewport.width,
            height: viewport.height,
            scroll_x: viewport.x,
            scroll_y: viewport.y,
            mask_count: masks.len(),
        })
    }

    fn visual_dom(&mut self, until: Instant, cancel: &AtomicBool) -> Result<Value> {
        self.command(
            "DOMSnapshot.captureSnapshot",
            json!({"computedStyles":STYLES}),
            until,
            cancel,
        )
    }
}

#[derive(Clone, Copy, Default)]
struct Paint {
    hidden: bool,
    graphic: bool,
    extended: bool,
    overlay: bool,
    padding: f64,
}

fn paint(styles: &[i64], strings: &[String]) -> Result<Paint> {
    if styles.len() != STYLES.len() {
        return Err(Error::Denied);
    }
    let value = |index: usize| string(strings, styles[index]).ok_or(Error::Denied);
    let [
        background,
        border,
        mask,
        content,
        filter,
        backdrop,
        text_shadow,
        box_shadow,
        outline,
        transform,
        blend,
        reflection,
        list_image,
        font,
        outset,
        perspective,
        rotate,
        scale,
        translate,
        offset_path,
        emphasis,
        stroke,
    ] = [
        4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
    ]
    .map(value);
    let graphic = background? != "none"
        || border? != "none"
        || mask? != "none"
        || !matches!(content?, "none" | "normal");
    let extended = filter? != "none"
        || text_shadow? != "none"
        || box_shadow? != "none"
        || outline? != "none"
        || transform? != "none"
        || reflection? != "none"
        || list_image? != "none"
        || outset? != "0"
        || perspective? != "none"
        || rotate? != "none"
        || scale? != "none"
        || translate? != "none"
        || offset_path? != "none"
        || emphasis? != "none"
        || stroke? != "0px";
    let overlay = backdrop? != "none" || blend? != "normal";
    let size = font?
        .strip_suffix("px")
        .and_then(|px| px.parse::<f64>().ok())
        .filter(|px| px.is_finite() && *px >= 0.)
        .ok_or(Error::Denied)?;
    Ok(Paint {
        hidden: style_hidden(styles, strings)?,
        graphic,
        extended,
        overlay,
        padding: (size * 2.).max(2.),
    })
}

struct MaskScope<'a> {
    url: &'a str,
    frame: &'a str,
    viewport: Viewport,
}

fn get_masks(
    snapshot: &Value,
    url: &str,
    frame: &str,
    viewport: Viewport,
    selected: &SelectedMasks,
    private_text: &impl Fn(&str) -> bool,
    until: Instant,
    cancel: &AtomicBool,
) -> Result<Vec<Region>> {
    let tree = Tree::deserialize(snapshot).map_err(|_| Error::Denied)?;
    let scope = MaskScope {
        url,
        frame,
        viewport,
    };
    plan_masks(&tree, &scope, selected, private_text, until, cancel)
}

fn plan_masks(
    tree: &Tree,
    scope: &MaskScope<'_>,
    selected: &SelectedMasks,
    private_text: &impl Fn(&str) -> bool,
    until: Instant,
    cancel: &AtomicBool,
) -> Result<Vec<Region>> {
    let document = tree.only_document(scope.url)?;
    if document.frame_id.and_then(|id| string(&tree.strings, id)) != Some(scope.frame) {
        return Err(Error::Denied);
    }
    let nodes = &document.nodes;
    let size = nodes.node_type.len();
    if size > MAX_NODES {
        return Err(Error::Limit);
    }
    let SelectedMasks::Exact(selected) = selected else {
        return Ok(vec![scope.viewport.all()]);
    };
    if selected.iter().any(|id| {
        nodes
            .backend_node_id
            .iter()
            .filter(|node| *node == id)
            .count()
            != 1
    }) {
        return Err(Error::Denied);
    }
    let layout = &document.layout;
    let mut styles = Vec::with_capacity(layout.node_index.len());
    let mut effects = vec![false; size];
    let mut shadow = vec![false; size];
    // DOMSnapshot flattens shadow roots and annotates the resulting node rows.
    let rare = &nodes.shadow_root_type;
    if rare.index.len() != rare.value.len() || rare.index.len() > size {
        return Err(Error::Denied);
    }
    for (&node, &kind) in rare.index.iter().zip(&rare.value) {
        if node >= size || string(&tree.strings, kind).is_none() {
            return Err(Error::Denied);
        }
        shadow[node] = true;
        if let Some(host) = nodes.parent(node)? {
            shadow[host] = true;
        }
    }
    for (node, kind) in nodes.node_type.iter().enumerate() {
        if *kind == 11
            && let Some(host) = nodes.parent(node)?
        {
            shadow[host] = true;
        }
    }
    for (&node, row) in layout.node_index.iter().zip(&layout.styles) {
        let style = if nodes.node_type[node] == 9 && row.is_empty() {
            Paint::default()
        } else {
            paint(row, &tree.strings)?
        };
        effects[node] |= style.extended;
        styles.push(style);
    }
    let mut private = vec![false; size];
    for node in 0..size {
        let attrs = Attributes::new(&nodes.attributes[node], &tree.strings)?;
        let tag = string(&tree.strings, nodes.node_name[node]).ok_or(Error::Denied)?;
        let parent = nodes.parent(node)?;
        let inherited_effect = parent.is_some_and(|parent| effects[parent]);
        let inherited_privacy = parent.is_some_and(|parent| private[parent]);
        effects[node] |= inherited_effect;
        private[node] = inherited_privacy
            || shadow[node]
            || attrs.protected()
            || protected_surface(tag)
            || selected.contains(&nodes.backend_node_id[node]);
    }
    let mut masks = Vec::new();
    let mut remainder = String::new();
    let mut spaced = String::new();
    for (row, (&node, bounds)) in layout.node_index.iter().zip(&layout.bounds).enumerate() {
        check(until, cancel)?;
        let style = styles[row];
        if bounds
            .iter()
            .any(|n| !n.is_finite() || n.abs() > MAX_COORDINATE)
            || bounds[2] < 0.
            || bounds[3] < 0.
        {
            return Err(Error::Denied);
        }
        if style.hidden || bounds[2] == 0. || bounds[3] == 0. {
            continue;
        }
        if style.overlay {
            return Err(Error::Denied);
        }
        let text = string(&tree.strings, layout.text[row]).unwrap_or_default();
        if private[node] || style.graphic || (!text.is_empty() && private_text(text)) {
            if effects[node] {
                return Err(Error::Denied);
            }
            if let Some(region) = scope.viewport.project(*bounds, style.padding) {
                masks.push(region);
                if masks.len() > MAX_MASKS {
                    return Ok(vec![scope.viewport.all()]);
                }
            }
        } else if !text.is_empty() {
            if spaced.len() + text.len() + 1 > MAX_TEXT {
                return Err(Error::Limit);
            }
            remainder.push_str(text);
            spaced.push_str(text);
            spaced.push(' ');
        }
    }
    if private_text(&remainder) || private_text(&spaced) {
        return Ok(vec![scope.viewport.all()]);
    }
    Ok(masks)
}

fn protected_surface(tag: &str) -> bool {
    tag.starts_with("::")
        || [
            "input", "textarea", "select", "option", "output", "iframe", "frame", "object",
            "embed", "svg", "math", "img", "canvas", "video", "audio",
        ]
        .iter()
        .any(|name| tag.eq_ignore_ascii_case(name))
}
