//! Structured reading rows: headings, paragraphs, tables, lists, images, editors and ARIA range
//! widgets, read from the DOM snapshot only (never from page-controlled getters).
//!
//! These rows are read-only. They never join `References::rows`, so a reading row can neither be
//! acted on nor change the identity of a control. Protected regions (`data-adl-sensitive`, a
//! secret or unknown classification) and `aria-hidden`/inert subtrees are never read; prose that
//! the page renders invisibly (display:none, zero size, hidden) is left out and reported as
//! `hidden_text` on the rows it would have belonged to.
//!
//! The text of every row is raw here: the engine redacts it (credentials always, personal data
//! unless the user opted in) before anything leaves the process.

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use super::{Node, Rendered};
use crate::snapshot::{Attributes, Document, string, unobserved_tag};
use crate::{DriverError as Error, Result};

/// Reading rows listed in one observation.
pub(super) const MAX_ROWS: usize = 1500;
/// Characters kept of one row's text (the reply clips further for the byte budget).
const MAX_TEXT_CHARS: usize = 8192;
/// Characters kept over all rows together.
const MAX_TOTAL_CHARS: usize = 256 * 1024;
/// The deepest row; deeper ones are reported as `depth_limit`.
const MAX_DEPTH: u64 = 64;
const MAX_WALK: usize = 128;
const MAX_HEADER: usize = 160;
const MAX_LABEL: usize = 512;
const MAX_VALUE: usize = 128;
const MAX_COLSPAN: u32 = 1000;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadingRole {
    Heading,
    Paragraph,
    /// Prose outside every other reading row (a `div` with its own text).
    Text,
    Table,
    Row,
    Cell,
    ColumnHeader,
    RowHeader,
    List,
    ListItem,
    Term,
    Definition,
    Image,
    /// A contenteditable host. Its text is its value; it is never an action target.
    Editor,
    Slider,
    Spinbutton,
}

impl ReadingRole {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Heading => "heading",
            Self::Paragraph => "paragraph",
            Self::Text => "text",
            Self::Table => "table",
            Self::Row => "row",
            Self::Cell => "cell",
            Self::ColumnHeader => "columnheader",
            Self::RowHeader => "rowheader",
            Self::List => "list",
            Self::ListItem => "listitem",
            Self::Term => "term",
            Self::Definition => "definition",
            Self::Image => "img",
            Self::Editor => "textbox",
            Self::Slider => "slider",
            Self::Spinbutton => "spinbutton",
        }
    }

    /// The row carries text of its own (as opposed to grouping other rows).
    const fn leaf(self) -> bool {
        matches!(
            self,
            Self::Heading
                | Self::Paragraph
                | Self::Cell
                | Self::ColumnHeader
                | Self::RowHeader
                | Self::ListItem
                | Self::Term
                | Self::Definition
                | Self::Editor
                | Self::Slider
                | Self::Spinbutton
        )
    }

    const fn container(self) -> bool {
        matches!(self, Self::Table | Self::Row | Self::List)
    }

    const fn cell(self) -> bool {
        matches!(self, Self::Cell | Self::ColumnHeader | Self::RowHeader)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub enum Step {
    Any,
    Number(f64),
}

/// Bounds and current value of a slider or spinbutton.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct RangeFacts {
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub step: Option<Step>,
    pub value: Option<String>,
}

impl RangeFacts {
    pub(super) fn empty(&self) -> bool {
        self.min.is_none() && self.max.is_none() && self.step.is_none() && self.value.is_none()
    }
}

fn number(text: Option<&str>) -> Option<f64> {
    let text = text?.trim();
    (!text.is_empty() && text.len() <= 64)
        .then(|| text.parse::<f64>().ok())
        .flatten()
        .filter(|value| value.is_finite())
}

/// Facts of a native `input type=range|number`, from its attributes and the snapshot's current value.
pub(super) fn native_range(attrs: Attributes<'_>, value: Option<&str>) -> RangeFacts {
    let step = attrs.get("step").and_then(|text| {
        if text.trim().eq_ignore_ascii_case("any") {
            Some(Step::Any)
        } else {
            number(Some(text)).map(Step::Number)
        }
    });
    RangeFacts {
        min: number(attrs.get("min")),
        max: number(attrs.get("max")),
        step,
        value: value
            .map(|text| text.chars().take(MAX_VALUE).collect::<String>())
            .filter(|text| !text.is_empty()),
    }
}

fn aria_range(attrs: Attributes<'_>) -> RangeFacts {
    RangeFacts {
        min: number(attrs.get("aria-valuemin")),
        max: number(attrs.get("aria-valuemax")),
        step: None,
        value: attrs
            .get("aria-valuenow")
            .map(|text| text.trim().chars().take(MAX_VALUE).collect::<String>())
            .filter(|text| !text.is_empty()),
    }
}

/// One reading row. `reference`, `parent_reference` and `order` are completed by the reference
/// table; the rest is final when collected.
#[derive(Clone, Debug, Serialize)]
pub struct ReadingRow {
    pub reference: String,
    #[serde(skip)]
    pub node: u32,
    #[serde(skip)]
    pub parent_node: Option<u32>,
    pub parent_reference: Option<String>,
    /// Document position, to merge with control rows.
    #[serde(skip)]
    pub order: u64,
    pub depth: u64,
    pub role: ReadingRole,
    /// The text the row reads (the value of an editor). Raw: the engine masks it.
    pub text: String,
    /// The accessible name from attributes (alt, aria-label, title).
    pub label: String,
    /// The source text was cut at the driver's own limit.
    pub text_clipped: bool,
    pub level: Option<u8>,
    /// 1-based column of a table cell, counting column spans.
    pub column: Option<u32>,
    /// Text of the column header over a table cell.
    pub header: Option<String>,
    /// Rendered-invisible prose was left out of this row.
    pub hidden_text: bool,
    pub range: Option<RangeFacts>,
    /// Attribute texts that can name the row, for the secret-label check.
    pub hints: Vec<String>,
}

#[derive(Default)]
pub(super) struct Found {
    pub rows: Vec<ReadingRow>,
    /// For each snapshot node: the backend id of the nearest reading row above it.
    pub above: Vec<Option<u32>>,
    pub limits: BTreeSet<&'static str>,
}

#[derive(Clone, Copy, Default)]
struct Ctx {
    skip: bool,
    region: bool,
    concealed: bool,
    /// Under a link or label: its text belongs to that control, not to a loose text row.
    owned: bool,
    editor: Option<usize>,
    block: usize,
    depth: u64,
}

#[derive(Clone, Copy)]
struct Cand {
    role: ReadingRole,
    level: Option<u8>,
}

#[derive(Default)]
struct Builder {
    text: String,
    chars: usize,
    clipped: bool,
    hidden: bool,
    last_block: Option<usize>,
    last_break: usize,
}

impl Builder {
    fn append(&mut self, piece: &str, block: usize, breaks: usize, separator: char, total: &mut usize) {
        if piece.is_empty() || self.clipped {
            return;
        }
        if !self.text.is_empty() && (self.last_block != Some(block) || self.last_break != breaks) {
            while self.text.ends_with(' ') {
                self.text.pop();
                self.chars -= 1;
            }
            if !self.text.is_empty() && !self.text.ends_with(separator) {
                self.text.push(separator);
                self.chars += 1;
            }
        }
        self.last_block = Some(block);
        self.last_break = breaks;
        let piece = if self.text.ends_with(' ') || self.text.is_empty() || self.text.ends_with('\n') {
            piece.trim_start_matches(' ')
        } else {
            piece
        };
        for ch in piece.chars() {
            if self.chars >= MAX_TEXT_CHARS || *total >= MAX_TOTAL_CHARS {
                self.clipped = true;
                break;
            }
            self.text.push(ch);
            self.chars += 1;
            *total += 1;
        }
    }

    fn finish(mut self) -> (String, bool, bool) {
        let trimmed = self.text.trim_matches([' ', '\n', '\t']).len();
        self.text.truncate(trimmed);
        let start = self.text.len() - self.text.trim_start_matches([' ', '\n', '\t']).len();
        self.text.drain(..start);
        (self.text, self.clipped, self.hidden)
    }
}

fn collapse(text: &str, preserve: bool) -> String {
    if preserve {
        return text
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .chars()
            .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
            .collect();
    }
    let mut result = String::with_capacity(text.len());
    let mut space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            space = true;
        } else if !ch.is_control() {
            if space {
                result.push(' ');
                space = false;
            }
            result.push(ch);
        }
    }
    if space && !result.is_empty() {
        result.push(' ');
    }
    result
}

fn attribute_text(attrs: Attributes<'_>, name: &str) -> String {
    attrs
        .get(name)
        .map(|text| {
            collapse(text, false)
                .trim()
                .chars()
                .take(MAX_LABEL)
                .collect::<String>()
        })
        .unwrap_or_default()
}

fn region_marker(attrs: Attributes<'_>) -> bool {
    attrs.get("data-adl-sensitive").is_some()
        || attrs.get("data-adl-classification").is_some_and(|class| {
            ["secret", "unknown"]
                .iter()
                .any(|name| class.trim().eq_ignore_ascii_case(name))
        })
}

fn editable(attrs: Attributes<'_>) -> bool {
    attrs.get("contenteditable").is_some_and(|value| {
        let value = value.trim();
        value.is_empty()
            || value.eq_ignore_ascii_case("true")
            || value.eq_ignore_ascii_case("plaintext-only")
    })
}

fn skipped_tag(name: &str) -> bool {
    unobserved_tag(name)
        || matches!(
            name,
            "OPTION" | "OPTGROUP" | "svg" | "math" | "TEXTAREA" | "SELECT" | "BUTTON" | "HEAD" | "TITLE"
                | "NOSCRIPT" | "INPUT" | "SVG" | "MATH"
        )
}

fn role_of(name: &str, attrs: Attributes<'_>) -> Option<Cand> {
    let level = |fallback: Option<u8>| {
        attrs
            .get("aria-level")
            .and_then(|text| text.trim().parse::<u8>().ok())
            .filter(|level| *level >= 1)
            .map(|level| level.min(6))
            .or(fallback)
    };
    let role = |role, level| Some(Cand { role, level });
    if let Some(explicit) = attrs
        .get("role")
        .and_then(|text| text.split_ascii_whitespace().next())
        .map(str::to_ascii_lowercase)
    {
        match explicit.as_str() {
            "heading" => return role(ReadingRole::Heading, level(Some(2))),
            "table" | "grid" | "treegrid" => return role(ReadingRole::Table, None),
            "row" => return role(ReadingRole::Row, None),
            "cell" | "gridcell" => return role(ReadingRole::Cell, None),
            "columnheader" => return role(ReadingRole::ColumnHeader, None),
            "rowheader" => return role(ReadingRole::RowHeader, None),
            "list" => return role(ReadingRole::List, None),
            "listitem" => return role(ReadingRole::ListItem, None),
            "img" | "image" if name != "IMG" => return role(ReadingRole::Image, None),
            "slider" if name != "INPUT" => return role(ReadingRole::Slider, None),
            "spinbutton" if name != "INPUT" => return role(ReadingRole::Spinbutton, None),
            "presentation" | "none" => return None,
            _ => {}
        }
    }
    let heading = |digit: u8| role(ReadingRole::Heading, Some(digit));
    match name {
        "H1" => heading(1),
        "H2" => heading(2),
        "H3" => heading(3),
        "H4" => heading(4),
        "H5" => heading(5),
        "H6" => heading(6),
        "P" => role(ReadingRole::Paragraph, None),
        "TABLE" => role(ReadingRole::Table, None),
        "TR" => role(ReadingRole::Row, None),
        "TD" => role(ReadingRole::Cell, None),
        "TH" => {
            let row = attrs.get("scope").is_some_and(|scope| {
                matches!(scope.trim().to_ascii_lowercase().as_str(), "row" | "rowgroup")
            });
            role(
                if row { ReadingRole::RowHeader } else { ReadingRole::ColumnHeader },
                None,
            )
        }
        "UL" | "OL" | "MENU" | "DL" => role(ReadingRole::List, None),
        "LI" => role(ReadingRole::ListItem, None),
        "DT" => role(ReadingRole::Term, None),
        "DD" => role(ReadingRole::Definition, None),
        "IMG" => role(ReadingRole::Image, None),
        _ => None,
    }
}

fn names_image(attrs: Attributes<'_>) -> String {
    for name in ["alt", "aria-label", "title"] {
        let text = attribute_text(attrs, name);
        if !text.is_empty() {
            return text;
        }
    }
    String::new()
}

fn hints(attrs: Attributes<'_>) -> Vec<String> {
    ["id", "name", "aria-label", "title", "placeholder", "data-testid"]
        .into_iter()
        .filter_map(|name| attrs.get(name))
        .map(|text| text.chars().take(MAX_LABEL).collect::<String>())
        .filter(|text| !text.is_empty())
        .collect()
}

struct Draft {
    index: usize,
    role: ReadingRole,
    level: Option<u8>,
    text: String,
    label: String,
    clipped: bool,
    hidden: bool,
    range: Option<RangeFacts>,
    colspan: u32,
}

fn above_cand(cand: &[Option<Cand>], parent: Option<usize>, chain: &[Option<usize>]) -> Option<usize> {
    parent.and_then(|parent| if cand[parent].is_some() { Some(parent) } else { chain[parent] })
}

pub(super) fn collect(
    strings: &[String],
    doc: &Document,
    rendered: &[Rendered<'_>],
    records: &[Node<'_>],
) -> Result<Found> {
    let nodes = &doc.nodes;
    let count = records.len();
    let mut limits = BTreeSet::new();
    let mut ctx: Vec<Ctx> = Vec::with_capacity(count);
    let mut cand: Vec<Option<Cand>> = vec![None; count];
    let mut cand_chain: Vec<Option<usize>> = Vec::with_capacity(count);
    let mut parents: Vec<Option<usize>> = Vec::with_capacity(count);
    for index in 0..count {
        let node = &records[index];
        let display = &rendered[index];
        let parent = nodes.parent(index)?;
        parents.push(parent);
        let inherited = parent.map(|parent| ctx[parent]).unwrap_or_default();
        let element = nodes.node_type[index] == 1;
        let mut next = Ctx {
            depth: if parent.is_some() { inherited.depth + 1 } else { 0 },
            block: inherited.block,
            ..inherited
        };
        if element {
            let attrs = node.attrs;
            next.region |= region_marker(attrs);
            next.skip |= skipped_tag(node.name)
                || attrs
                    .get("aria-hidden")
                    .is_some_and(|value| value.trim().eq_ignore_ascii_case("true"));
            next.concealed |= display.hidden
                || attrs.get("hidden").is_some()
                || attrs.get("inert").is_some();
            next.owned |= matches!(node.name, "A" | "LABEL");
            if display.block {
                next.block = index;
            }
            let live = !next.skip && !next.region && !next.concealed && display.box_present;
            if next.editor.is_none() && live && editable(attrs) {
                next.editor = Some(index);
                cand[index] = Some(Cand { role: ReadingRole::Editor, level: None });
            } else if next.editor.is_none() && live {
                cand[index] = role_of(node.name, attrs);
                if cand[index].is_some_and(|cand| cand.role == ReadingRole::Image)
                    && names_image(attrs).is_empty()
                {
                    cand[index] = None;
                }
            }
            if next.depth > MAX_DEPTH && cand[index].is_some() {
                cand[index] = None;
                limits.insert("depth_limit");
            }
        }
        cand_chain.push(above_cand(&cand, parent, &cand_chain));
        ctx.push(next);
    }

    // Text, in document order, into every row it belongs to.
    let mut builders: BTreeMap<usize, Builder> = BTreeMap::new();
    let mut groups: BTreeMap<usize, Builder> = BTreeMap::new();
    let mut breaks = 0usize;
    let mut total = 0usize;
    for index in 0..count {
        if nodes.node_type[index] == 1 && records[index].name == "BR" && !ctx[index].skip {
            breaks += 1;
            continue;
        }
        if nodes.node_type[index] != 3 {
            continue;
        }
        let here = ctx[index];
        if here.skip || here.region {
            continue;
        }
        let raw = string(strings, nodes.node_value[index]).unwrap_or_default();
        if raw.trim().is_empty() {
            continue;
        }
        let display = &rendered[index];
        let visible = !here.concealed && !display.hidden && display.text.is_some();
        let text = visible.then(|| collapse(display.text.unwrap_or_default(), display.preserve));
        let mut covered = false;
        let mut crossed = false;
        let mut ancestor = parents[index];
        for _ in 0..MAX_WALK {
            let Some(at) = ancestor else { break };
            if let Some(found) = cand[at] {
                if found.role.container() && found.role != ReadingRole::Row {
                    crossed = true;
                } else if found.role.leaf() && !crossed {
                    let builder = builders.entry(at).or_default();
                    match &text {
                        Some(text) => {
                            let separator = if found.role == ReadingRole::Editor || display.preserve {
                                '\n'
                            } else {
                                ' '
                            };
                            builder.append(text, here.block, breaks, separator, &mut total);
                            covered = true;
                        }
                        None => builder.hidden = true,
                    }
                    if found.role == ReadingRole::Editor {
                        crossed = true;
                    }
                }
            }
            ancestor = parents[at];
        }
        if !covered && !here.owned && here.editor.is_none() {
            let group = groups.entry(here.block).or_default();
            match &text {
                Some(text) => group.append(text, here.block, breaks, ' ', &mut total),
                None => group.hidden = true,
            }
        }
    }
    if total >= MAX_TOTAL_CHARS {
        limits.insert("element_limit");
    }

    // Drafts, in document order. A group row sits on its block element and never has children.
    let mut drafts: Vec<Draft> = Vec::new();
    let mut by_index: BTreeMap<usize, usize> = BTreeMap::new();
    let mut group_drafts: Vec<(usize, Draft)> = Vec::new();
    for (index, found) in cand.iter().enumerate() {
        let Some(found) = *found else { continue };
        let node = &records[index];
        let attrs = node.attrs;
        let builder = builders.remove(&index).unwrap_or_default();
        let (text, clipped, hidden) = builder.finish();
        let label = match found.role {
            ReadingRole::Image => names_image(attrs),
            ReadingRole::Editor | ReadingRole::Slider | ReadingRole::Spinbutton => {
                attribute_text(attrs, "aria-label")
            }
            _ => String::new(),
        };
        let range = matches!(found.role, ReadingRole::Slider | ReadingRole::Spinbutton)
            .then(|| aria_range(attrs))
            .filter(|facts| !facts.empty());
        let colspan = attrs
            .get("colspan")
            .and_then(|text| text.trim().parse::<u32>().ok())
            .map_or(1, |span| span.clamp(1, MAX_COLSPAN));
        let keep = match found.role {
            role if role.leaf() && !matches!(role, ReadingRole::Editor | ReadingRole::Slider | ReadingRole::Spinbutton) => {
                !text.is_empty()
            }
            _ => true,
        };
        if !keep {
            continue;
        }
        by_index.insert(index, drafts.len());
        drafts.push(Draft {
            index,
            role: found.role,
            level: found.level,
            text: if found.role == ReadingRole::Image { String::new() } else { text },
            label,
            clipped,
            hidden,
            range,
            colspan,
        });
    }
    for (block, builder) in groups {
        let (text, clipped, hidden) = builder.finish();
        if text.is_empty() {
            continue;
        }
        group_drafts.push((
            block,
            Draft {
                index: block,
                role: ReadingRole::Text,
                level: None,
                text,
                label: String::new(),
                clipped,
                hidden,
                range: None,
                colspan: 1,
            },
        ));
    }

    // A grouping row is kept only with something below it: every kept row pulls the grouping
    // rows above it in.
    let mut kept: Vec<bool> = drafts.iter().map(|draft| !draft.role.container()).collect();
    let pull = |kept: &mut [bool], start: Option<usize>| {
        let mut at = start;
        while let Some(index) = at {
            if let Some(&position) = by_index.get(&index) {
                if kept[position] {
                    break;
                }
                kept[position] = true;
            }
            at = cand_chain[index];
        }
    };
    for position in 0..drafts.len() {
        if !drafts[position].role.container() {
            pull(&mut kept, cand_chain[drafts[position].index]);
        }
    }
    for (block, _) in &group_drafts {
        pull(&mut kept, if cand[*block].is_some() { Some(*block) } else { cand_chain[*block] });
    }

    // Final rows, in document order, with the nearest kept row above as parent.
    let mut entries: Vec<(usize, u8, Draft)> = Vec::new();
    for (position, draft) in drafts.into_iter().enumerate() {
        if kept[position] {
            entries.push((draft.index, 1, draft));
        }
    }
    for (block, draft) in group_drafts {
        entries.push((block, 0, draft));
    }
    entries.sort_by_key(|(index, rank, _)| (*index, *rank));
    if entries.len() > MAX_ROWS {
        entries.truncate(MAX_ROWS);
        limits.insert("element_limit");
    }
    let kept_rows: BTreeMap<usize, usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, (_, rank, _))| *rank == 1)
        .map(|(position, (index, _, _))| (*index, position))
        .collect();
    let nearest = |start: Option<usize>| -> Option<usize> {
        let mut at = start;
        while let Some(index) = at {
            if let Some(&position) = kept_rows.get(&index) {
                return Some(position);
            }
            at = cand_chain[index];
        }
        None
    };
    let mut parent_of: Vec<Option<usize>> = Vec::with_capacity(entries.len());
    for (index, rank, _) in &entries {
        let start = if *rank == 0 && cand[*index].is_some() { Some(*index) } else { cand_chain[*index] };
        parent_of.push(nearest(start));
    }

    // Table geometry: columns and the header over each column.
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); entries.len()];
    for (position, parent) in parent_of.iter().enumerate() {
        if let Some(parent) = parent {
            children[*parent].push(position);
        }
    }
    let mut columns: BTreeMap<usize, u32> = BTreeMap::new();
    for (position, (_, _, draft)) in entries.iter().enumerate() {
        if draft.role != ReadingRole::Row {
            continue;
        }
        let mut next = 1;
        for child in &children[position] {
            if entries[*child].2.role.cell() {
                columns.insert(*child, next);
                next = next.saturating_add(entries[*child].2.colspan);
            }
        }
    }
    let mut table_headers: BTreeMap<usize, BTreeMap<u32, String>> = BTreeMap::new();
    for (position, (_, _, draft)) in entries.iter().enumerate() {
        if draft.role != ReadingRole::Table {
            continue;
        }
        let header_row = children[position].iter().copied().find(|row| {
            entries[*row].2.role == ReadingRole::Row
                && children[*row]
                    .iter()
                    .any(|cell| entries[*cell].2.role == ReadingRole::ColumnHeader)
        });
        if let Some(row) = header_row {
            let mut map = BTreeMap::new();
            for cell in &children[row] {
                let (_, _, header) = &entries[*cell];
                if header.role == ReadingRole::ColumnHeader
                    && let Some(&column) = columns.get(cell)
                {
                    map.entry(column).or_insert_with(|| header.text.chars().take(MAX_HEADER).collect::<String>());
                }
            }
            table_headers.insert(position, map);
        }
    }
    let row_text: BTreeMap<usize, (String, bool)> = entries
        .iter()
        .enumerate()
        .filter(|(_, (_, _, draft))| draft.role == ReadingRole::Row)
        .map(|(position, _)| {
            let cells: Vec<&Draft> = children[position]
                .iter()
                .map(|child| &entries[*child].2)
                .filter(|draft| draft.role.cell())
                .collect();
            let text: String = cells
                .iter()
                .map(|draft| draft.text.as_str())
                .collect::<Vec<_>>()
                .join(" | ");
            let clipped = cells.iter().any(|draft| draft.clipped) || text.chars().count() > MAX_TEXT_CHARS;
            (position, (text.chars().take(MAX_TEXT_CHARS).collect(), clipped))
        })
        .collect();

    let mut rows = Vec::with_capacity(entries.len());
    let mut row_at: Vec<Option<u32>> = vec![None; count];
    for (position, (index, rank, draft)) in entries.into_iter().enumerate() {
        let backend = nodes.backend_node_id.get(index).copied().unwrap_or_default();
        if backend == 0 {
            return Err(Error::Browser);
        }
        if rank == 1 {
            row_at[index] = Some(backend);
        }
        let parent = parent_of[position];
        let (header, column) = if draft.role.cell() {
            let column = columns.get(&position).copied();
            let table = parent.and_then(|row| parent_of[row]);
            let header = (draft.role == ReadingRole::Cell)
                .then(|| {
                    table
                        .and_then(|table| table_headers.get(&table))
                        .zip(column)
                        .and_then(|(map, column)| map.get(&column).cloned())
                })
                .flatten();
            (header, column)
        } else {
            (None, None)
        };
        let (text, clipped) = match row_text.get(&position) {
            Some((text, clipped)) => (text.clone(), *clipped),
            None => (draft.text, draft.clipped),
        };
        let attrs = records[index].attrs;
        rows.push(ReadingRow {
            reference: String::new(),
            node: backend,
            parent_node: parent.and_then(|parent| rows.get(parent)).map(|row: &ReadingRow| row.node),
            parent_reference: None,
            order: index as u64,
            depth: ctx[index].depth,
            role: draft.role,
            text,
            label: draft.label,
            text_clipped: clipped,
            level: draft.level,
            column,
            header,
            hidden_text: draft.hidden,
            range: draft.range,
            hints: hints(attrs),
        });
    }
    let mut above: Vec<Option<u32>> = Vec::with_capacity(count);
    for index in 0..count {
        let value = parents[index].and_then(|parent| row_at[parent].or(above[parent]));
        above.push(value);
    }
    Ok(Found { rows, above, limits })
}

