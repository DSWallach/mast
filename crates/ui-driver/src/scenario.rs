//! YAML scenario runner (batch mode) for the headless UI driver.
//!
//! A scenario is a world plus a list of steps (`open`, `click`, `hover`,
//! `type`, `key`, `scroll`, `settle`, `reset`, `expect`). `Scenario::parse`
//! reads it; `launch` runs it from outside the sandbox by re-executing a test
//! binary inside `run_isolated`, where `serve_scenario` builds the world,
//! opens the app and plays every step in one process. Nothing here is reachable
//! from the installed binary: the crate is test-only.
//!
//! `expect` is polled: until it holds or `timeout_ms` (default 8000) passes the
//! runner settles and retries, so a step that waits on the Mock agent needs no
//! explicit wait. An ambiguous locator is an error at once, never retried.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_yaml::Value;

use crate::environment::ScratchDirectories;
use crate::serve;
use crate::session::{Session, Timing};
use crate::template::Template;
use crate::tree::{Frame, LocateError};
use crate::world::SmallWorld;

pub const DEFAULT_EXPECT_TIMEOUT_MS: u64 = 8000;
const IDLE_TIMEOUT: Duration = Duration::from_secs(20);

/// Name of the ignored test (in the test binary passed to `launch`) that
/// calls `serve_scenario` inside the sandbox.
pub const SERVE_TEST: &str = "scenario_serve";

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct World {
    #[serde(default = "default_preset")]
    pub preset: String,
    #[serde(default = "default_seed")]
    pub seed: u64,
    #[serde(default)]
    pub mock: Option<String>,
    #[serde(default)]
    pub shape: Option<PathBuf>,
}

fn default_preset() -> String {
    SmallWorld::PRESET.to_owned()
}
fn default_seed() -> u64 {
    1
}

fn validate_preset(preset: &str, shape_available: bool) -> Result<(), String> {
    if !matches!(preset, "medium" | "scale") { SmallWorld::preset_name(preset)?; }
    if preset == "scale" && !shape_available {
        return Err("scale preset requires world.shape or MAST_UI_DRIVER_SHAPE".into());
    }
    Ok(())
}

impl Default for World {
    fn default() -> Self {
        Self {
            preset: default_preset(),
            seed: 1,
            mock: None,
            shape: None,
        }
    }
}

impl World {
    /// Read and validate private scale dimensions before allocating scratch.
    pub fn shape_bytes(&self) -> Result<Option<Vec<u8>>, String> {
        if self.preset != "scale" { return Ok(None); }
        let path = self.shape.clone().or_else(|| std::env::var_os("MAST_UI_DRIVER_SHAPE").map(PathBuf::from))
            .ok_or("scale preset requires world.shape or MAST_UI_DRIVER_SHAPE")?;
        let bytes = std::fs::read(path).map_err(|e| format!("cannot read world shape: {e}"))?;
        let shape = serde_json::from_slice(&bytes).map_err(|e| format!("invalid world shape: {e}"))?;
        SmallWorld::shaped(self.seed, "scale", &shape)?;
        Ok(Some(bytes))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
pub enum Screenshot {
    #[default]
    #[serde(rename = "on-fail")]
    OnFail,
    #[serde(rename = "every-step")]
    EveryStep,
    #[serde(rename = "off")]
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Settle {
    /// Draw until the tree is stable.
    Quiet,
    /// Also wait until the agent is idle (no Stop button).
    Idle,
}

/// `[min, max]` limits, in pixels, on one edge or size of a region.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoundsCheck {
    pub top_edge_within: Option<[f32; 2]>,
    /// Distance from the region's bottom edge to the window's bottom.
    pub bottom_edge_within: Option<[f32; 2]>,
    pub left_edge_within: Option<[f32; 2]>,
    /// Distance from the region's right edge to the window's right.
    pub right_edge_within: Option<[f32; 2]>,
    pub width_within: Option<[f32; 2]>,
    pub height_within: Option<[f32; 2]>,
    /// A locator for a region this one must sit wholly inside (a button
    /// inside its card, say). A clipped child still has a node, so
    /// `visible` alone cannot tell.
    pub inside: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Perf {
    /// Draws of the preceding step that were not frame-callback (animated) draws.
    pub max_draws: Option<u64>,
    pub max_draw_ms: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Expect {
    pub visible: Option<String>,
    pub not_visible: Option<String>,
    /// With `visible`: whether the element holds keyboard focus.
    pub focused: Option<bool>,
    /// With `visible`: the element's value (a text input's contents).
    pub value: Option<String>,
    pub text: Option<String>,
    pub not_text: Option<String>,
    /// Restricts `text` / `not_text` to the subtree of this locator.
    pub within: Option<String>,
    #[serde(default)]
    pub bounds: BTreeMap<String, BoundsCheck>,
    pub perf: Option<Perf>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Open { chat: String },
    Click(String),
    Hover(String),
    /// Right-click the element, which opens its context menu.
    RightClick(String),
    /// Close the app and boot it again on the data it wrote, with no fixture restore.
    Restart,
    Type { into: String, text: String },
    Key(String),
    Scroll { at: String, dx: f32, dy: f32 },
    Settle(Settle),
    Reset,
    ArtifactRenderCheck {
        html: String,
        screenshots: bool,
        max_bytes: usize,
        expect_omitted: bool,
    },
    /// The seeded chat declares `await_background` with a watched job (host
    /// `local`), as a worker waiting on a build does.
    JobWait { name: String, slot: String },
    /// The watched job finishes: its completion receipt appears and the engine
    /// wakes the chat.
    JobFinish { name: String },
    Expect(Expect),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    pub action: Action,
    /// The step as written, one line of JSON, for reports.
    pub source: String,
    pub criterion: Option<String>,
    pub caption: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Scenario {
    pub name: String,
    pub world: World,
    pub screenshot: Screenshot,
    pub steps: Vec<Step>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Raw {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    world: World,
    #[serde(default)]
    screenshot: Screenshot,
    steps: Vec<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TypeArgs {
    into: String,
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenArgs {
    chat: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScrollArgs {
    at: String,
    #[serde(default)]
    dx: f32,
    #[serde(default)]
    dy: f32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ArtifactRenderCheckArgs {
    html: String,
    #[serde(default = "default_true")]
    screenshots: bool,
    #[serde(default = "default_render_check_max_bytes")]
    max_bytes: usize,
    #[serde(default)]
    expect_omitted: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JobWaitArgs {
    name: String,
    #[serde(default = "default_job_slot")]
    slot: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct JobFinishArgs {
    name: String,
}

fn default_job_slot() -> String {
    "h".into()
}

fn default_true() -> bool {
    true
}

fn default_render_check_max_bytes() -> usize {
    4096
}

const STEP_NAMES: &str = "open, click, right_click, hover, type, key, scroll, settle, reset, restart, artifact_render_check, job_wait, job_finish, expect";

fn string_arg(value: &Value, step: &str) -> Result<String, String> {
    value
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("`{step}` takes a string"))
}

fn parse_step(value: &Value) -> Result<Action, String> {
    // `reset` and `settle` may be written bare: `- reset`.
    if let Some(name) = value.as_str() {
        return match name {
            "reset" => Ok(Action::Reset),
            "restart" => Ok(Action::Restart),
            "settle" => Ok(Action::Settle(Settle::Quiet)),
            other => Err(format!("unknown step {other:?}; known steps: {STEP_NAMES}")),
        };
    }
    let map = value
        .as_mapping()
        .ok_or("a step is a mapping like `click: \"#id\"`")?;
    if map.len() != 1 {
        return Err(format!("a step has exactly one key, found {}", map.len()));
    }
    let (key, arg) = map.iter().next().expect("one entry");
    let key = key.as_str().ok_or("a step name must be a string")?;
    let args = |e: serde_yaml::Error| format!("`{key}`: {e}");
    match key {
        "open" => {
            let a: OpenArgs = serde_yaml::from_value(arg.clone()).map_err(args)?;
            if a.chat.contains('"') {
                return Err("`open`: chat title must not contain a double quote".into());
            }
            Ok(Action::Open { chat: a.chat })
        }
        "click" => Ok(Action::Click(string_arg(arg, key)?)),
        "right_click" => Ok(Action::RightClick(string_arg(arg, key)?)),
        "hover" => Ok(Action::Hover(string_arg(arg, key)?)),
        "key" => Ok(Action::Key(string_arg(arg, key)?)),
        "type" => {
            let a: TypeArgs = serde_yaml::from_value(arg.clone()).map_err(args)?;
            Ok(Action::Type {
                into: a.into,
                text: a.text,
            })
        }
        "scroll" => {
            let a: ScrollArgs = serde_yaml::from_value(arg.clone()).map_err(args)?;
            if a.dx == 0.0 && a.dy == 0.0 {
                return Err("`scroll`: dx and dy are both zero".into());
            }
            Ok(Action::Scroll {
                at: a.at,
                dx: a.dx,
                dy: a.dy,
            })
        }
        "settle" => match arg.as_str() {
            Some("idle") => Ok(Action::Settle(Settle::Idle)),
            Some("quiet") => Ok(Action::Settle(Settle::Quiet)),
            None if arg.is_null() => Ok(Action::Settle(Settle::Quiet)),
            _ => Err("`settle` takes `idle` or `quiet`".into()),
        },
        "reset" if arg.is_null() => Ok(Action::Reset),
        "reset" => Err("`reset` takes no arguments".into()),
        "restart" if arg.is_null() => Ok(Action::Restart),
        "restart" => Err("`restart` takes no arguments".into()),
        "artifact_render_check" => {
            let a: ArtifactRenderCheckArgs = serde_yaml::from_value(arg.clone()).map_err(args)?;
            if a.html.trim().is_empty() {
                return Err("`artifact_render_check`: html must not be empty".into());
            }
            if a.max_bytes == 0 {
                return Err("`artifact_render_check`: max_bytes must be > 0".into());
            }
            Ok(Action::ArtifactRenderCheck {
                html: a.html,
                screenshots: a.screenshots,
                max_bytes: a.max_bytes,
                expect_omitted: a.expect_omitted,
            })
        }
        "job_wait" => {
            let a: JobWaitArgs = serde_yaml::from_value(arg.clone()).map_err(args)?;
            Ok(Action::JobWait { name: a.name, slot: a.slot })
        }
        "job_finish" => {
            let a: JobFinishArgs = serde_yaml::from_value(arg.clone()).map_err(args)?;
            Ok(Action::JobFinish { name: a.name })
        }
        "expect" => {
            let e: Expect = serde_yaml::from_value(arg.clone()).map_err(args)?;
            validate_expect(&e)?;
            Ok(Action::Expect(e))
        }
        other => Err(format!("unknown step {other:?}; known steps: {STEP_NAMES}")),
    }
}

fn validate_expect(e: &Expect) -> Result<(), String> {
    let checks = [
        e.visible.is_some(),
        e.not_visible.is_some(),
        e.text.is_some(),
        e.not_text.is_some(),
        !e.bounds.is_empty(),
        e.perf.is_some(),
    ];
    if !checks.contains(&true) {
        return Err(
            "`expect` has no checks (visible, not_visible, text, not_text, bounds, perf)".into(),
        );
    }
    if (e.focused.is_some() || e.value.is_some()) && e.visible.is_none() {
        return Err("`expect`: `focused` and `value` need `visible`".into());
    }
    if e.within.is_some() && e.text.is_none() && e.not_text.is_none() {
        return Err("`expect`: `within` needs `text` or `not_text`".into());
    }
    if let Some(perf) = &e.perf
        && perf.max_draws.is_none()
        && perf.max_draw_ms.is_none()
    {
        return Err("`expect`: `perf` needs max_draws or max_draw_ms".into());
    }
    Ok(())
}

fn parse_captioned_step(mut value: Value) -> Result<Step, String> {
    let (criterion, caption) = match value.as_mapping_mut() {
        Some(map) => {
            let mut take = |name: &str| {
                map.remove(Value::String(name.into()))
                    .map(|value| {
                        string_arg(&value, name).and_then(|text| {
                            if text.trim().is_empty() {
                                Err(format!("`{name}` must not be blank"))
                            } else {
                                Ok(text)
                            }
                        })
                    })
                    .transpose()
            };
            (take("criterion")?, take("caption")?)
        }
        None => (None, None),
    };
    let action = parse_step(&value)?;
    let source = serde_json::to_string(&value).map_err(|e| e.to_string())?;
    Ok(Step { action, source, criterion, caption })
}

impl Scenario {
    /// Parse a scenario. `fallback_name` names it when the YAML has no `name`.
    pub fn parse(yaml: &str, fallback_name: &str) -> Result<Self, String> {
        let raw: Raw = serde_yaml::from_str(yaml).map_err(|e| format!("invalid scenario: {e}"))?;
        validate_preset(
            &raw.world.preset,
            raw.world.shape.is_some() || std::env::var_os("MAST_UI_DRIVER_SHAPE").is_some(),
        )?;
        if let Some(name) = &raw.world.mock {
            serve::Config::from_json(&serde_json::json!({"mock": name}))?;
        }
        if raw.steps.is_empty() {
            return Err("invalid scenario: `steps` is empty".into());
        }
        let mut steps = Vec::new();
        for (index, value) in raw.steps.into_iter().enumerate() {
            let step = parse_captioned_step(value).map_err(|e| format!("step {}: {e}", index + 1))?;
            steps.push(step);
        }
        let name = raw.name.unwrap_or_else(|| fallback_name.to_owned());
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
            return Err("scenario name must contain only letters, numbers, hyphens or underscores".into());
        }
        Ok(Self {
            name,
            world: raw.world,
            screenshot: raw.screenshot,
            steps,
        })
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let stem = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        Self::parse(&text, &stem).map_err(|e| format!("{}: {e}", path.display()))
    }
}

// ---- reports ---------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StepReport {
    pub index: usize,
    pub source: String,
    pub criterion: Option<String>,
    pub caption: Option<String>,
    pub expect: Option<Expect>,
    pub frame: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storyboard_region: Option<[f64; 4]>,
    pub wall_ms: f64,
    pub ok: bool,
    pub draws: u32,
    pub animated: u32,
    pub draw_ms: f64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Report {
    pub name: String,
    pub ok: bool,
    pub steps: Vec<StepReport>,
    /// Files left in the output directory (tree, PNGs).
    pub artifacts: Vec<String>,
    pub storyboard: Option<String>,
    pub notes: Vec<String>,
}

impl Report {
    pub fn failure(&self) -> Option<&StepReport> {
        self.steps.iter().find(|s| !s.ok)
    }

    pub fn summary(&self) -> String {
        let mut out = String::new();
        for s in &self.steps {
            out.push_str(&format!(
                "  {} step {}: {}  [draws={} animated={} draw_ms={:.1}]\n",
                if s.ok { "ok  " } else { "FAIL" },
                s.index,
                s.source,
                s.draws,
                s.animated,
                s.draw_ms
            ));
            if let Some(error) = &s.error {
                for line in error.lines() {
                    out.push_str(&format!("        {line}\n"));
                }
            }
        }
        for note in &self.notes {
            out.push_str(&format!("  note: {note}\n"));
        }
        for artifact in &self.artifacts {
            out.push_str(&format!("  artifact: {artifact}\n"));
        }
        out.push_str(&format!(
            "{} {}\n",
            if self.ok { "PASS" } else { "FAIL" },
            self.name
        ));
        out
    }
}

// ---- running ---------------------------------------------------------------

enum CheckError {
    /// Not true yet; retried until the timeout.
    Unmet(String),
    /// Wrong however long we wait (ambiguous or malformed locator).
    Fatal(String),
}

fn locate(frame: &Frame, locator: &str) -> Result<Option<usize>, CheckError> {
    match frame.resolve(locator) {
        Ok(m) => Ok(Some(m.node.unwrap_or(usize::MAX))),
        Err(LocateError::NotFound(_)) => Ok(None),
        Err(e) => Err(CheckError::Fatal(e.to_string())),
    }
}

fn subtree_text(frame: &Frame, root: usize, out: &mut String) {
    let node = &frame.nodes[root];
    for part in [&node.label, &node.value].into_iter().flatten() {
        out.push_str(part);
        out.push('\n');
    }
    for &child in &node.children {
        subtree_text(frame, child, out);
    }
}

fn in_range(label: &str, actual: f32, [lo, hi]: [f32; 2]) -> Result<(), CheckError> {
    if (lo..=hi).contains(&actual) {
        Ok(())
    } else {
        Err(CheckError::Unmet(format!(
            "{label} is {actual}, wanted {lo}..={hi}"
        )))
    }
}

fn check_frame(frame: &Frame, e: &Expect) -> Result<(), CheckError> {
    if let Some(locator) = &e.visible {
        let Some(index) = locate(frame, locator)? else {
            return Err(CheckError::Unmet(format!("{locator} is not visible")));
        };
        if let Some(want) = e.focused {
            let focused = frame.nodes.get(index).is_some_and(|n| n.focused);
            if focused != want {
                return Err(CheckError::Unmet(format!(
                    "{locator} focused={focused}, wanted {want}"
                )));
            }
        }
        if let Some(want) = &e.value {
            let value = frame
                .nodes
                .get(index)
                .and_then(|n| n.value.clone())
                .unwrap_or_default();
            if &value != want {
                return Err(CheckError::Unmet(format!(
                    "{locator} value is {value:?}, wanted {want:?}"
                )));
            }
        }
    }
    if let Some(locator) = &e.not_visible
        && locate(frame, locator)?.is_some()
    {
        return Err(CheckError::Unmet(format!("{locator} is visible")));
    }
    if e.text.is_some() || e.not_text.is_some() {
        let mut haystack = String::new();
        match &e.within {
            Some(locator) => match locate(frame, locator)? {
                Some(index) if index != usize::MAX => subtree_text(frame, index, &mut haystack),
                Some(_) => {
                    return Err(CheckError::Fatal(format!(
                        "{locator} has no a11y node to read text from"
                    )));
                }
                None => {
                    return Err(CheckError::Unmet(format!(
                        "{locator} (within) is not visible"
                    )));
                }
            },
            None => haystack = frame.all_text(),
        }
        let scope = e
            .within
            .as_deref()
            .map(|w| format!(" within {w}"))
            .unwrap_or_default();
        if let Some(text) = &e.text
            && !haystack.contains(text.as_str())
        {
            return Err(CheckError::Unmet(format!("text {text:?} not found{scope}")));
        }
        if let Some(text) = &e.not_text
            && haystack.contains(text.as_str())
        {
            return Err(CheckError::Unmet(format!(
                "text {text:?} is present{scope}"
            )));
        }
    }
    for (selector, check) in &e.bounds {
        // A bare name is a debug selector; anything else is a full locator.
        let locator = if selector.starts_with('#') || selector.contains(['[', '=']) {
            selector.clone()
        } else {
            format!("#{selector}")
        };
        let rect = match frame.resolve_with_bounds(&locator) {
            Ok((_, rect)) => rect,
            Err(LocateError::NotFound(_)) => {
                return Err(CheckError::Unmet(format!("{locator} is not visible")));
            }
            Err(e) => return Err(CheckError::Fatal(e.to_string())),
        };
        let [x, y, w, h] = rect;
        let (vw, vh) = frame.viewport;
        let at = |what: &str| format!("{locator} {what}");
        if let Some(r) = check.top_edge_within {
            in_range(&at("top edge"), y, r)?;
        }
        if let Some(r) = check.bottom_edge_within {
            in_range(&at("bottom edge gap"), vh - (y + h), r)?;
        }
        if let Some(r) = check.left_edge_within {
            in_range(&at("left edge"), x, r)?;
        }
        if let Some(r) = check.right_edge_within {
            in_range(&at("right edge gap"), vw - (x + w), r)?;
        }
        if let Some(r) = check.width_within {
            in_range(&at("width"), w, r)?;
        }
        if let Some(r) = check.height_within {
            in_range(&at("height"), h, r)?;
        }
        if let Some(outer) = &check.inside {
            let [ox, oy, ow, oh] = match frame.resolve_with_bounds(outer) {
                Ok((_, rect)) => rect,
                Err(LocateError::NotFound(_)) => {
                    return Err(CheckError::Unmet(format!(
                        "{outer} (inside) is not visible"
                    )));
                }
                Err(e) => return Err(CheckError::Fatal(e.to_string())),
            };
            // Half a pixel of slack for rounding at the edges.
            let slack = 0.5;
            let outside = x + slack < ox
                || y + slack < oy
                || x + w > ox + ow + slack
                || y + h > oy + oh + slack;
            if outside {
                return Err(CheckError::Unmet(format!(
                    "{locator} [{x:.0},{y:.0} {w:.0}x{h:.0}] is not inside \
                     {outer} [{ox:.0},{oy:.0} {ow:.0}x{oh:.0}]"
                )));
            }
        }
    }
    Ok(())
}

fn check_perf(perf: &Perf, timing: &Timing) -> Result<(), String> {
    let drawn = u64::from(timing.draws.saturating_sub(timing.animated));
    if let Some(max) = perf.max_draws
        && drawn > max
    {
        return Err(format!(
            "perf: {drawn} draws ({} animated excluded), max {max}",
            timing.animated
        ));
    }
    if let Some(max) = perf.max_draw_ms
        && timing.draw_ms > max
    {
        return Err(format!(
            "perf: {:.1}ms of draw time, max {max}",
            timing.draw_ms
        ));
    }
    Ok(())
}

fn add(total: &mut Timing, t: &Timing) {
    total.draws += t.draws;
    total.animated += t.animated;
    total.draw_ms += t.draw_ms;
    total.wall_ms += t.wall_ms;
    total.nodes = t.nodes;
}

fn agent_idle(frame: &Frame) -> bool {
    let has = |name: &str| {
        frame
            .nodes
            .iter()
            .any(|n| n.selector.as_deref() == Some(name))
            || frame.loose_bounds.iter().any(|(k, _)| k == name)
    };
    !has("composer-stop")
}

struct Runner<'a> {
    scratch: &'a ScratchDirectories,
    template: Template,
    world: SmallWorld,
    runtime: std::sync::Arc<tokio::runtime::Runtime>,
    render: bool,
    session: Option<Session>,
    out: PathBuf,
    report: Report,
}

impl Runner<'_> {
    fn session(&mut self) -> &mut Session {
        self.session.as_mut().expect("session is open")
    }

    fn save_tree(&mut self, name: &str) {
        if self.session.is_none() {
            return;
        }
        let frame = self.session().frame();
        let text = format!(
            "{}\n# regions without an a11y node\n{}",
            frame.render(),
            frame.render_selectors()
        );
        let path = self.out.join(name);
        if std::fs::write(&path, text).is_ok() {
            self.report
                .artifacts
                .push(path.to_string_lossy().into_owned());
        }
    }

    fn save_png(&mut self, name: &str) -> Result<(), String> {
        if !self.render {
            let note = "png skipped: the renderer is off (pass --render)".to_owned();
            if !self.report.notes.contains(&note) {
                self.report.notes.push(note);
            }
            return Ok(());
        }
        let path = self.out.join(name);
        let Some(session) = self.session.as_mut() else {
            return Err("the app is not running".into());
        };
        session.png(&path)?;
        self.report.artifacts.push(path.to_string_lossy().into_owned());
        Ok(())
    }

    fn expect(&mut self, e: &Expect, last: &Timing) -> Result<(), String> {
        let timeout = Duration::from_millis(e.timeout_ms.unwrap_or(DEFAULT_EXPECT_TIMEOUT_MS));
        let started = Instant::now();
        loop {
            match check_frame(self.session().frame(), e) {
                Ok(()) => break,
                Err(CheckError::Fatal(m)) => return Err(m),
                Err(CheckError::Unmet(m)) => {
                    if started.elapsed() >= timeout {
                        return Err(format!("{m} (after {}ms)", timeout.as_millis()));
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(100));
            self.session().settle();
        }
        match &e.perf {
            Some(perf) => check_perf(perf, last),
            None => Ok(()),
        }
    }

    fn act(&mut self, action: &Action, last: &mut Timing) -> Result<(), String> {
        let timing = match action {
            Action::Open { chat } => self.session().click(&format!("button[name=\"{chat}\"]"))?,
            Action::Click(locator) => self.session().click(locator)?,
            Action::Hover(locator) => self.session().hover(locator)?,
            Action::RightClick(locator) => self.session().right_click(locator)?,
            Action::Restart => {
                self.session().shutdown_engine().map_err(|error| format!("restart: {error}"))?;
                self.session = None;
                let session = serve::reboot_session(
                    self.scratch,
                    &self.template,
                    &self.world,
                    &self.runtime,
                    self.render,
                )?;
                self.session = Some(session);
                self.session().settle()
            }
            Action::Type { into, text } => self.session().type_text(into, text)?,
            Action::Key(chord) => self.session().key(chord)?,
            Action::Scroll { at, dx, dy } => self.session().scroll(at, *dx, *dy)?,
            Action::Settle(Settle::Quiet) => self.session().settle(),
            Action::Settle(Settle::Idle) => {
                let started = Instant::now();
                let mut total = Timing::default();
                loop {
                    let t = self.session().settle();
                    add(&mut total, &t);
                    if agent_idle(self.session().frame()) {
                        break;
                    }
                    if started.elapsed() > IDLE_TIMEOUT {
                        return Err(format!(
                            "agent still busy after {}s (composer-stop is showing)",
                            IDLE_TIMEOUT.as_secs()
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                total
            }
            Action::Reset => {
                if self.world.preset == SmallWorld::SCHEDULED_PINS {
                    self.session().shutdown_engine()?;
                }
                self.session = None; // drop the app before its stores are replaced
                let session = serve::boot_session(
                    self.scratch,
                    &self.template,
                    &self.world,
                    &self.runtime,
                    self.render,
                    true,
                )?;
                self.session = Some(session);
                self.session().settle()
            }
            Action::ArtifactRenderCheck {
                html,
                screenshots,
                max_bytes,
                expect_omitted,
            } => {
                let chat = self
                    .world
                    .chats
                    .first()
                    .ok_or("`artifact_render_check`: world has no seeded chat")?;
                let chat_id = chat.id.clone();
                let space_id = chat.space_id.clone();
                let worktree = crate::materialize::worktree_path(self.scratch, &chat.worktree);
                let seq = self.report.steps.len();
                let filename = format!("w1-render-check-{seq}.fragment.html");
                self.session().artifact_render_check(
                    &chat_id,
                    &space_id,
                    &worktree,
                    &filename,
                    html,
                    *screenshots,
                    *max_bytes,
                    *expect_omitted,
                )?
            }
            Action::JobWait { name, slot } => {
                let chat = self.world.chats.first().ok_or("`job_wait`: world has no seeded chat")?;
                let (chat_id, space_id) = (chat.id.clone(), chat.space_id.clone());
                let receipts = crate::materialize::worktree_path(self.scratch, &chat.worktree);
                // SAFETY: the scenario runner is single-threaded here and nothing else reads the variable.
                unsafe { std::env::set_var("MAST_JOB_RECEIPT_DIR", &receipts) };
                self.session().job_wait(&chat_id, &space_id, name, slot)?
            }
            Action::JobFinish { name } => {
                self.session().job_finish(name, &std::env::var("MAST_JOB_RECEIPT_DIR").unwrap_or_default())?
            }
            Action::Expect(_) => unreachable!("handled by the caller"),
        };
        *last = timing;
        Ok(())
    }
}

/// Play `scenario` on the scratch root. Must run inside `run_isolated`.
/// Artifacts go to `out`. Setup failures come back as a failed report.
pub fn serve_scenario(
    scenario: &Scenario,
    scratch: &ScratchDirectories,
    out: &Path,
    render: bool,
    flow_stamp: Option<&str>,
) -> Report {
    let flow = flow_stamp.is_some();
    let mut report = Report { name: scenario.name.clone(), ..Report::default() };
    let setup = (|| -> Result<Runner<'_>, String> {
        let config = serve::Config {
            preset: scenario.world.preset.clone(),
            seed: scenario.world.seed,
            render,
            mock: scenario.world.mock.clone(),
        };
        serve::apply_mock(&config)?;
        let runtime = serve::new_runtime()?;
        let world = match config.preset.as_str() {
            "small" => SmallWorld::small(config.seed),
            "medium" => {
                SmallWorld::shaped(config.seed, "medium", &crate::shape::WorldShape::medium())?
            }
            "scale" => {
                let path = scenario
                    .world
                    .shape
                    .clone()
                    .or_else(|| std::env::var_os("MAST_UI_DRIVER_SHAPE").map(PathBuf::from))
                    .ok_or("scale preset requires a shape file")?;
                let bytes =
                    std::fs::read(path).map_err(|e| format!("cannot read world shape: {e}"))?;
                let shape = serde_json::from_slice(&bytes)
                    .map_err(|e| format!("invalid world shape: {e}"))?;
                SmallWorld::shaped(config.seed, "scale", &shape)?
            }
            preset => SmallWorld::from_preset(preset, config.seed)?,
        };
        let template = serve::build_template(scratch, &world, &runtime)?;
        let session = serve::boot_session(scratch, &template, &world, &runtime, render, true)?;
        Ok(Runner {
            scratch,
            template,
            world,
            runtime,
            render,
            session: Some(session),
            out: out.to_path_buf(),
            report: Report {
                name: scenario.name.clone(),
                ..Report::default()
            },
        })
    })();
    let mut runner = match setup {
        Ok(r) => r,
        Err(e) => {
            report.steps.push(StepReport {
                index: 0,
                source: "setup".into(),
                error: Some(e),
                ..StepReport::default()
            });
            return report;
        }
    };
    let _ = std::fs::create_dir_all(out);
    let mut last = Timing::default();
    runner.session().settle();
    let mut failed = false;
    for (i, step) in scenario.steps.iter().enumerate() {
        let index = i + 1;
        let expect = match &step.action {
            Action::Expect(expect) => Some(expect.clone()),
            _ => None,
        };
        if failed {
            runner.report.steps.push(StepReport {
                index,
                source: step.source.clone(),
                criterion: step.criterion.clone(),
                caption: step.caption.clone(),
                expect,
                error: Some("not reached after an earlier failure".into()),
                ..StepReport::default()
            });
            continue;
        }
        let before = last.clone();
        let step_started = Instant::now();
        let mut result = match &step.action {
            Action::Expect(e) => runner.expect(e, &last),
            action => runner.act(action, &mut last),
        };
        let (draws, animated, draw_ms) = if matches!(step.action, Action::Expect(_)) || last == before {
            (0, 0, 0.0)
        } else {
            (last.draws, last.animated, last.draw_ms)
        };
        let wall_ms = step_started.elapsed().as_secs_f64() * 1000.0;
        let mut frame = None;
        if flow || scenario.screenshot == Screenshot::EveryStep {
            let filename = format!("{}-{index:02}.png", scenario.name);
            match runner.save_png(&filename) {
                Ok(()) if render => frame = Some(filename),
                Ok(()) => {}
                Err(error) if result.is_ok() => result = Err(format!("capture frame: {error}")),
                Err(error) => runner.report.notes.push(format!("capture frame: {error}")),
            }
        }
        runner.report.steps.push(StepReport {
            index,
            source: step.source.clone(),
            criterion: step.criterion.clone(),
            caption: step.caption.clone(),
            expect,
            frame,
            storyboard_region: None,
            wall_ms,
            ok: result.is_ok(),
            draws,
            animated,
            draw_ms,
            error: result.as_ref().err().cloned(),
        });
        if result.is_err() {
            failed = true;
            runner.save_tree("fail-tree.txt");
            if (flow || scenario.screenshot != Screenshot::Off)
                && let Err(error) = runner.save_png("fail.png")
            {
                runner.report.notes.push(format!("capture failure: {error}"));
            }
            if !flow {
                break;
            }
        }
    }
    runner.report.ok = !failed;
    let mut report = std::mem::take(&mut runner.report);
    drop(runner.session.take());
    if let Some(stamp) = flow_stamp {
        match crate::storyboard::render(out, &mut report.steps, stamp) {
            Ok(path) => {
                report.storyboard = Some(path.file_name().unwrap().to_string_lossy().into_owned());
                report.artifacts.push(path.to_string_lossy().into_owned());
            }
            Err(error) => {
                report.ok = false;
                report.notes.push(format!("storyboard: {error}"));
            }
        }
    }
    report
}

// ---- outside the sandbox ---------------------------------------------------

/// Run one scenario file from outside the sandbox: allocate a scratch root,
/// re-execute `exe` (a test binary exposing `SERVE_TEST`) inside
/// `run_isolated`, then collect the report and artifacts into `out`.
pub fn launch(
    exe: &Path,
    account_home: &Path,
    scenario_path: &Path,
    out: &Path,
    render: bool,
) -> Result<Report, String> {
    let scenario = Scenario::load(scenario_path)?; // fail on bad YAML before any sandbox
    let shape = scenario.world.shape_bytes()?;
    std::fs::create_dir_all(out).map_err(|e| e.to_string())?;
    let scratch = ScratchDirectories::create(account_home).map_err(|e| e.to_string())?;
    let ctl = serve::control_dir(scratch.root());
    std::fs::create_dir_all(ctl.join("artifacts")).map_err(|e| e.to_string())?;
    let original = std::fs::read_to_string(scenario_path).map_err(|e| e.to_string())?;
    let mut yaml: serde_yaml::Value = serde_yaml::from_str(&original).map_err(|e| e.to_string())?;
    if let Some(bytes) = shape {
        let shape_path = ctl.join("shape.json");
        std::fs::write(&shape_path, bytes).map_err(|e| e.to_string())?;
        yaml["world"]["shape"] =
            serde_yaml::Value::String(shape_path.to_string_lossy().into_owned());
    }
    std::fs::write(
        ctl.join("scenario.yaml"),
        serde_yaml::to_string(&yaml).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    std::fs::write(ctl.join("name"), &scenario.name).map_err(|e| e.to_string())?;
    std::fs::write(ctl.join("render"), if render { "1" } else { "0" }).map_err(|e| e.to_string())?;
    if let Ok(stamp) = std::env::var("MAST_SCENARIO_FLOW") {
        std::fs::write(ctl.join("flow"), stamp).map_err(|e| e.to_string())?;
    }
    let args = [SERVE_TEST, "--ignored", "--exact", "--test-threads=1", "--nocapture"];
    let args: Vec<&std::ffi::OsStr> = args.iter().map(std::ffi::OsStr::new).collect();
    let output = scratch.run_isolated(account_home, exe, &args);
    let result = (|| -> Result<Report, String> {
        let output = output.map_err(|e| format!("could not start the sandbox: {e}"))?;
        let text = std::fs::read_to_string(ctl.join("report.json")).map_err(|_| {
            format!(
                "no report written ({}):\n{}\n{}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        })?;
        let mut report: Report = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        // Move artifacts out of the scratch root, which is about to go.
        let mut moved = Vec::new();
        for artifact in &report.artifacts {
            let name = Path::new(artifact).file_name().ok_or("bad artifact path")?;
            let from = ctl.join("artifacts").join(name);
            let to = out.join(name);
            std::fs::copy(&from, &to).map_err(|e| format!("copy {}: {e}", to.display()))?;
            moved.push(to.to_string_lossy().into_owned());
        }
        report.artifacts = moved;
        let report_path = out.join("report.json");
        let report_json = serde_json::to_vec_pretty(&report).map_err(|e| e.to_string())?;
        std::fs::write(&report_path, report_json).map_err(|e| format!("{}: {e}", report_path.display()))?;
        Ok(report)
    })();
    // The scratch root is ours: created above by ScratchDirectories::create.
    let _ = std::fs::remove_dir_all(scratch.root());
    result
}

/// The inside half, for the `SERVE_TEST` test: read what `launch` wrote,
/// play the scenario and write `report.json` into the control directory.
pub fn serve_from_control() -> Result<(), String> {
    let scratch = ScratchDirectories::from_env().map_err(|e| e.to_string())?;
    let ctl = serve::control_dir(scratch.root());
    let read =
        |name: &str| std::fs::read_to_string(ctl.join(name)).map_err(|e| format!("{name}: {e}"));
    let name = read("name")?;
    let scenario = Scenario::parse(&read("scenario.yaml")?, &name)?;
    let render = read("render")?.trim() == "1";
    let artifacts = ctl.join("artifacts");
    let flow_stamp = if ctl.join("flow").is_file() { Some(read("flow")?) } else { None };
    let report = serve_scenario(&scenario, &scratch, &artifacts, render, flow_stamp.as_deref());
    std::fs::write(
        ctl.join("report.json"),
        serde_json::to_string(&report).map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())
}

/// Scenario files in `dir`, sorted.
pub fn scenario_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "yaml" || x == "yml"))
        .collect();
    files.sort();
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    const PINS_RESTART_BREADCRUMBS: &str = "scheduled-pins-restart-phases.log";
    const PIN_MENU_ACTION: &str = "#chat-menu-pin";

    #[test]
    #[ignore = "requires an available host sandbox"]
    fn scheduled_pins_restart_drains_writes_and_retries_failed_save() {
        let home = std::env::var_os("MAST_TEST_ORIGINAL_HOME").expect("original account home");
        let home = Path::new(&home);
        let scratch = ScratchDirectories::create(home).unwrap();
        let args = [
            "scenario::tests::scheduled_pins_restart_inside_sandbox",
            "--ignored",
            "--exact",
            "--nocapture",
        ]
        .map(std::ffi::OsStr::new);
        let output = scratch
            .run_isolated(home, &std::env::current_exe().unwrap(), &args)
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "sandboxed restart regression exited with {}\n{stdout}\n{}\nRestart phases:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr),
            std::fs::read_to_string(scratch.root().join(PINS_RESTART_BREADCRUMBS))
                .unwrap_or_else(|error| format!("unable to read restart phases: {error}")),
        );
    }

    #[test]
    #[ignore = "started by the sandboxed restart regression launcher"]
    fn scheduled_pins_restart_inside_sandbox() {
        use std::io::Write as _;
        use std::os::unix::fs::MetadataExt;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex, mpsc};
        use std::time::Duration;

        use mast_engine::{EngineProfile, InstanceLock};
        use mast_engine::driver_hooks::{PinsRestartHooks, install_pins_restart_hooks};
        use mast_proto::{SidebarPinChange, SidebarPreferencesState, SidebarSectionChange};
        use mast_rpc::methods;
        use tokio::sync::oneshot;

        use crate::session::CancelShutdownWait;

        const WEEKLY: &str = "#outline-row-scheduled-fixture-task-1-0";
        const MORNING: &str = "#outline-row-scheduled-fixture-task-1-1";
        const WAIT: Duration = Duration::from_secs(15);

        let scratch = ScratchDirectories::from_env().unwrap();
        let breadcrumbs = Mutex::new(
            std::fs::File::create(scratch.root().join(PINS_RESTART_BREADCRUMBS)).unwrap(),
        );
        // GPUI can draw while flushing effects inside a single scheduler tick
        // or input dispatch. Keep a separate deadline for those calls so the
        // launcher gets a diagnostic even if the UI thread never returns.
        let (phases, progress) = mpsc::channel();
        std::thread::spawn(move || {
            let mut phase = "booting the initial fixture";
            loop {
                match progress.recv_timeout(Duration::from_secs(60)) {
                    Ok(next) => phase = next,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        eprintln!("scheduled-pins restart stalled for 60 seconds while {phase}");
                        std::process::exit(124);
                    }
                }
            }
        });
        let checkpoint = Arc::new(move |phase: &'static str| {
            let mut breadcrumbs = breadcrumbs.lock().unwrap();
            writeln!(breadcrumbs, "{phase}").unwrap();
            breadcrumbs.sync_data().unwrap();
            phases.send(phase).unwrap();
        });
        checkpoint("booting the initial fixture");
        let runtime = serve::new_runtime().unwrap();
        let world = SmallWorld::from_preset("scheduled-pins", 1).unwrap();
        let template = serve::build_template(&scratch, &world, &runtime).unwrap();
        let session =
            serve::boot_session(&scratch, &template, &world, &runtime, false, true).unwrap();
        let profile = EngineProfile::local(scratch.data()).unwrap();
        let store_root = profile.store_root();
        let mut runner = Runner {
            scratch: &scratch,
            template,
            world,
            runtime: runtime.clone(),
            render: false,
            session: Some(session),
            out: scratch.root().to_path_buf(),
            report: Report::default(),
        };

        let lock_path = scratch.data().join("engine.lock");
        let lock_inode = std::fs::metadata(&lock_path).unwrap().ino();
        let mut timing = Timing::default();
        checkpoint("checking the fixture RPC boundary and submitting the initial pins");
        let owner = runner.session().restart_owner();
        for (method, params) in [
            (methods::PROJECT_DOCUMENT_INVENTORY, serde_json::json!({})),
            (methods::WATCH_ARTIFACT_RENDER_REQUESTS, serde_json::json!({})),
            (methods::MUTATE, serde_json::json!({"op": "deleteChat"})),
            (
                methods::MUTATE,
                serde_json::json!({
                    "op": "changeSidebarPin",
                    "change": SidebarPinChange::Unpin { session_id: "unrelated".into() },
                }),
            ),
            (methods::SCHEDULED_TASKS, serde_json::json!({"action": "runNow"})),
            (
                methods::WATCH_DOC_MESSAGES,
                serde_json::json!({"chatId": "missing-fixture-run", "openingTail": true}),
            ),
            (
                methods::WATCH_QUEUE,
                serde_json::json!({"chatId": "missing-fixture-run"}),
            ),
        ] {
            let error = runtime
                .block_on(owner.rpc().call(method, params))
                .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("outside the scheduled-pins fixture RPC boundary"),
                "{error}"
            );
        }
        let (reply_release, reply_gate) = oneshot::channel();
        let reply_gate = Mutex::new(Some(reply_gate));
        let (admitted, admitted_started) = oneshot::channel();
        let (admitted_release, admitted_gate) = oneshot::channel();
        let admitted_write = Mutex::new(Some((admitted, admitted_gate)));
        let pin_calls = Arc::new(AtomicUsize::new(0));
        let (fence_waiting, fence_polled) = oneshot::channel();
        let fence_waiting = Mutex::new(Some(fence_waiting));
        let (save_waiting, save_started) = mpsc::channel();
        let (save_release, save_gate) = mpsc::channel();
        let save_gate = Mutex::new(Some(save_gate));
        let (stopping, writer_waiting) = oneshot::channel();
        let stopping = Mutex::new(Some(stopping));
        let writer_started = Arc::new(AtomicBool::new(false));
        let writer_finished = Arc::new(AtomicBool::new(false));
        let (ledger_start, ledger_started) = oneshot::channel();
        let (ledger_release, ledger_gate) = mpsc::channel();
        let ledger_job = Mutex::new(Some((ledger_start, ledger_gate)));
        let (ledger_join, ledger_joining) = oneshot::channel();
        let ledger_join = Mutex::new(Some(ledger_join));
        let ledger_finished = Arc::new(AtomicBool::new(false));
        let ledger_joins = Arc::new(AtomicUsize::new(0));
        let ledger_joins_at_failure = Arc::new(AtomicUsize::new(0));
        let final_saves = Arc::new(AtomicUsize::new(0));
        let teardowns = Arc::new(AtomicUsize::new(0));
        install_pins_restart_hooks(
            store_root,
            PinsRestartHooks {
                before_pin_write: Box::new({
                    let pin_calls = pin_calls.clone();
                    move || {
                        let gate = (pin_calls.fetch_add(1, Ordering::SeqCst) == 1)
                            .then(|| admitted_write.lock().unwrap().take().unwrap());
                        Box::pin(async move {
                            if let Some((admitted, release)) = gate {
                                admitted.send(()).unwrap();
                                tokio::time::timeout(WAIT, release).await.unwrap().unwrap();
                            }
                            Ok(())
                        })
                    }
                }),
                before_reply: Box::new(move || {
                    let gate = reply_gate.lock().unwrap().take();
                    Box::pin(async move {
                        if let Some(gate) = gate {
                            tokio::time::timeout(WAIT, gate).await.unwrap().unwrap();
                        }
                        Ok(())
                    })
                }),
                before_debounced_save: Box::new({
                    let writer_started = writer_started.clone();
                    move |pins| {
                        if pins.iter().any(|pin| pin == "fixture-task-1-0")
                            && let Some(gate) = save_gate.lock().unwrap().take()
                        {
                            writer_started.store(true, Ordering::SeqCst);
                            save_waiting.send(()).unwrap();
                            gate.recv_timeout(WAIT).unwrap();
                        }
                    }
                }),
                after_debounced_save: Box::new({
                    let writer_started = writer_started.clone();
                    let writer_finished = writer_finished.clone();
                    move || {
                        if writer_started.load(Ordering::SeqCst) {
                            writer_finished.store(true, Ordering::SeqCst);
                        }
                    }
                }),
                teardown_started: Box::new({
                    let teardowns = teardowns.clone();
                    move || {
                        teardowns.fetch_add(1, Ordering::SeqCst);
                    }
                }),
                writer_waiting: Box::new(move || {
                    if let Some(stopping) = stopping.lock().unwrap().take() {
                        let _ = stopping.send(());
                    }
                }),
                ingress_waiting: Box::new(move || {
                    if let Some(waiting) = fence_waiting.lock().unwrap().take() {
                        let _ = waiting.send(());
                    }
                }),
                ledger_job: Some(Arc::new({
                    let ledger_finished = ledger_finished.clone();
                    move || {
                        if let Some((started, release)) = ledger_job.lock().unwrap().take() {
                            let _ = started.send(());
                            release.recv_timeout(WAIT).unwrap();
                            ledger_finished.store(true, Ordering::SeqCst);
                        }
                    }
                })),
                ledger_joining: Some(Box::new({
                    let ledger_joins = ledger_joins.clone();
                    move || {
                        ledger_joins.fetch_add(1, Ordering::SeqCst);
                        if let Some(joining) = ledger_join.lock().unwrap().take() {
                            let _ = joining.send(());
                        }
                    }
                })),
                before_final_save: Box::new({
                    let writer_finished = writer_finished.clone();
                    let ledger_finished = ledger_finished.clone();
                    let ledger_joins = ledger_joins.clone();
                    let ledger_joins_at_failure = ledger_joins_at_failure.clone();
                    let final_saves = final_saves.clone();
                    move || {
                        assert!(writer_finished.load(Ordering::SeqCst));
                        assert!(ledger_finished.load(Ordering::SeqCst));
                        if final_saves.fetch_add(1, Ordering::SeqCst) == 2 {
                            assert_eq!(
                                ledger_joins.load(Ordering::SeqCst),
                                ledger_joins_at_failure.load(Ordering::SeqCst),
                                "save retry must skip the ledger join",
                            );
                        }
                    }
                }),
            },
        );

        // Queue Morning behind Weekly's held reply. Hold the old writer
        // inside its actual blocking save before requesting a restart.
        for row in [WEEKLY, MORNING] {
            toggle_scheduled_pin(&mut runner, row);
        }
        save_started
            .recv_timeout(WAIT)
            .expect("profile registry writer should reach the held save after Weekly is pinned");
        runner.session().pin_drain_timeout = Duration::ZERO;
        let error = runner.act(&Action::Restart, &mut timing).unwrap_err();
        assert!(
            error.contains("timed out waiting for sidebar pin acknowledgements"),
            "{error}"
        );
        assert!(owner.same_engine(&runner.session().restart_owner()));
        assert!(InstanceLock::holder(scratch.data()).is_some());
        assert_eq!(std::fs::metadata(&lock_path).unwrap().ino(), lock_inode);
        runner.session().pin_drain_timeout = WAIT;

        // The same session accepts new UI edits after deadline refusal.
        // Toggle Morning twice, so that the intended final state is pinned.
        for _ in 0..2 {
            toggle_scheduled_pin(&mut runner, MORNING);
        }

        let pin = serde_json::json!({
            "op": "changeSidebarPin",
            "change": SidebarPinChange::Section {
                change: SidebarSectionChange::PinScheduled {
                    task_id: "fixture-task-1-0".into(),
                    pinned: true,
                },
            },
        });
        // Admit a real engine call outside the UI queue and cancel its client.
        // The write is held before execution, so the transport fence must join
        // it even though no UI acknowledgement or reply waiter can see it.
        let caller = runtime.spawn({
            let owner = owner.clone();
            let pin = pin.clone();
            async move { owner.rpc().call(mast_rpc::methods::MUTATE, pin).await }
        });
        runtime.block_on(async {
            tokio::time::timeout(WAIT, admitted_started)
                .await
                .unwrap()
                .unwrap()
        });
        caller.abort();
        assert!(runtime.block_on(caller).unwrap_err().is_cancelled());

        let (drain_pending, drain_started) = oneshot::channel();
        runner.session().drain_pending = Some(drain_pending);
        let (cancel_first, cancel_wait) = oneshot::channel();
        let (second_started, second_wait) = oneshot::channel();
        runner.session().cancel_shutdown_wait = Some(CancelShutdownWait {
            cancel_first: cancel_wait,
            second_started,
        });
        let path = scratch.data().to_owned();
        let gates = runtime.spawn({
            let owner = owner.clone();
            let writer_finished = writer_finished.clone();
            let ledger_finished = ledger_finished.clone();
            let final_saves = final_saves.clone();
            async move {
                tokio::time::timeout(WAIT, drain_started)
                    .await
                    .unwrap()
                    .unwrap();
                reply_release.send(()).unwrap();
                tokio::time::timeout(WAIT, fence_polled)
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(final_saves.load(Ordering::SeqCst), 0);
                assert!(InstanceLock::holder(&path).is_some());
                let error =
                    tokio::time::timeout(WAIT, owner.rpc().call(mast_rpc::methods::MUTATE, pin))
                        .await
                        .unwrap()
                        .unwrap_err();
                assert!(error.to_string().contains("connection closed"), "{error}");
                admitted_release.send(()).unwrap();
                tokio::time::timeout(WAIT, writer_waiting)
                    .await
                    .unwrap()
                    .unwrap();
                cancel_first.send(()).unwrap();
                tokio::time::timeout(WAIT, second_wait)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(!writer_finished.load(Ordering::SeqCst));
                assert_eq!(final_saves.load(Ordering::SeqCst), 0);
                assert!(InstanceLock::holder(&path).is_some());
                save_release.send(()).unwrap();
                tokio::time::timeout(WAIT, ledger_started)
                    .await
                    .unwrap()
                    .unwrap();
                tokio::time::timeout(WAIT, ledger_joining)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(writer_finished.load(Ordering::SeqCst));
                assert!(!ledger_finished.load(Ordering::SeqCst));
                assert_eq!(final_saves.load(Ordering::SeqCst), 0);
                assert!(InstanceLock::holder(&path).is_some());
                ledger_release.send(()).unwrap();
            }
        });
        checkpoint("draining the gated writers and reopening the first session");
        runner.act(&Action::Restart, &mut timing).unwrap();
        runtime.block_on(gates).unwrap();
        assert!(!owner.same_engine(&runner.session().restart_owner()));
        runtime.block_on(owner.shutdown()).unwrap();
        assert_eq!(final_saves.load(Ordering::SeqCst), 1);
        assert_eq!(teardowns.load(Ordering::SeqCst), 1);
        assert_eq!(pin_calls.load(Ordering::SeqCst), 5);
        assert_eq!(std::fs::metadata(&lock_path).unwrap().ino(), lock_inode);
        collapse_scheduled_with_pins_visible(&mut runner);
        for row in [WEEKLY, MORNING] {
            runner
                .expect(
                    &Expect {
                        visible: Some(row.into()),
                        ..Expect::default()
                    },
                    &timing,
                )
                .unwrap();
        }

        // A real SQLite failure must abort restart with the same lock held.
        // Remove the trigger and retry without discarding the accepted unpin.
        checkpoint("opening the Morning run in the reopened fixture");
        runner.session().click(MORNING).unwrap();
        runner
            .expect(
                &Expect {
                    visible: Some("#transcript-region".into()),
                    ..Expect::default()
                },
                &timing,
            )
            .unwrap();
        let run_owner = runner.session().restart_owner();
        let mut existing_run_watch = runtime.block_on(async {
            let mut watch = run_owner
                .rpc()
                .subscribe(
                    methods::WATCH_DOC_MESSAGES,
                    serde_json::json!({"chatId": "fixture-task-1-1-run", "openingTail": true}),
                )
                .await
                .unwrap();
            let opening = tokio::time::timeout(WAIT, watch.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(opening["historyPending"], true);
            watch
        });
        checkpoint("installing the final-save failure trigger");
        let conn = rusqlite::Connection::open_with_flags(
            store_root.join("docs.sqlite3"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        )
        .unwrap();
        conn.busy_timeout(Duration::from_secs(5)).unwrap();
        conn.execute_batch(&format!(
            "CREATE TRIGGER fail_registry_save BEFORE INSERT ON snapshots
             WHEN NEW.doc_id = '{}'
             BEGIN SELECT RAISE(FAIL, 'injected registry save failure'); END;",
            mast_doc::REGISTRY_DOC_ID,
        ))
        .unwrap();
        checkpoint("opening the Weekly pin menu with the Morning run open");
        open_scheduled_pin_menu(&mut runner, WEEKLY);
        checkpoint("dispatching the Weekly unpin click");
        runner.session().dispatch_test_click(PIN_MENU_ACTION).unwrap();
        checkpoint("drawing and settling after the Weekly unpin click");
        runner.session().settle();
        checkpoint("finished settling after the Weekly unpin click");
        let retry_owner = runner.session().restart_owner();
        runner.session().shutdown_progress = Some(checkpoint.clone());
        checkpoint("entering checked shutdown with the final-save failure trigger installed");
        let error = runner.act(&Action::Restart, &mut timing).unwrap_err();
        checkpoint("checked shutdown returned an error");
        assert!(error.contains("injected registry save failure"), "{error}");
        checkpoint("waiting for the retained run subscription to close");
        runtime.block_on(async {
            tokio::time::timeout(WAIT, async {
                while existing_run_watch.recv().await.is_some() {}
            })
            .await
            .expect("old run subscription should close");
        });
        checkpoint("received EOF on the retained run subscription");
        assert!(retry_owner.same_engine(&runner.session().restart_owner()));
        assert!(InstanceLock::holder(scratch.data()).is_some());
        assert_eq!(final_saves.load(Ordering::SeqCst), 2);
        assert_eq!(teardowns.load(Ordering::SeqCst), 2);
        ledger_joins_at_failure.store(ledger_joins.load(Ordering::SeqCst), Ordering::SeqCst);
        checkpoint("removing the trigger and retrying the final save");
        conn.execute_batch("DROP TRIGGER fail_registry_save")
            .unwrap();
        drop(conn);
        runner.act(&Action::Restart, &mut timing).unwrap();
        assert!(!retry_owner.same_engine(&runner.session().restart_owner()));
        assert_eq!(final_saves.load(Ordering::SeqCst), 3);
        assert_eq!(teardowns.load(Ordering::SeqCst), 2);
        assert_eq!(std::fs::metadata(&lock_path).unwrap().ino(), lock_inode);
        collapse_scheduled_with_pins_visible(&mut runner);
        runner
            .expect(
                &Expect {
                    visible: Some(MORNING.into()),
                    not_visible: Some(WEEKLY.into()),
                    ..Expect::default()
                },
                &timing,
            )
            .unwrap();
        checkpoint("checking that rejection and deadline leave the session editable");
        let reject_once = AtomicBool::new(true);
        install_pins_restart_hooks(
            store_root,
            PinsRestartHooks {
                before_pin_write: Box::new(move || {
                    let reject = reject_once.swap(false, Ordering::SeqCst);
                    Box::pin(async move {
                        if reject {
                            Err("injected pin rejection".into())
                        } else {
                            Ok(())
                        }
                    })
                }),
                before_reply: Box::new(|| Box::pin(async { Ok(()) })),
                before_debounced_save: Box::new(|_| {}),
                after_debounced_save: Box::new(|| {}),
                ingress_waiting: Box::new(|| {}),
                ledger_job: None,
                ledger_joining: None,
                teardown_started: Box::new(|| panic!("refusal must skip teardown")),
                writer_waiting: Box::new(|| {}),
                before_final_save: Box::new(|| panic!("refusal must skip final save")),
            },
        );
        runner
            .session()
            .click("#outline-disclosure-scheduled")
            .unwrap();
        toggle_scheduled_pin(&mut runner, WEEKLY);
        let rejecting_owner = runner.session().restart_owner();
        let error = runner.act(&Action::Restart, &mut timing).unwrap_err();
        assert!(error.contains("injected pin rejection"), "{error}");
        assert!(rejecting_owner.same_engine(&runner.session().restart_owner()));
        assert!(InstanceLock::holder(scratch.data()).is_some());
        assert_eq!(std::fs::metadata(&lock_path).unwrap().ino(), lock_inode);
        toggle_scheduled_pin(&mut runner, WEEKLY);
        let started = std::time::Instant::now();
        while runner.session().pin_writes_pending().unwrap() {
            assert!(
                started.elapsed() < WAIT,
                "editable session did not acknowledge a pin"
            );
            runner.session().settle();
        }
        // Let the sidebar's own acknowledgement timer expire during the UI
        // drain. It must discard the old queued intent and accept a later one
        // on the same shell, behind the original request still on the wire.
        // Keep Scheduled expanded so optimistic unpins cannot hide the
        // controls this test needs for the queue and post-refusal edits.
        let (reply_started, reply_held) = mpsc::channel();
        let (release_reply, hold_reply) = oneshot::channel();
        let first_reply = Mutex::new(Some((reply_started, hold_reply)));
        let (followup_applied, followup_confirmed) = mpsc::channel();
        let pin_replies = Arc::new(AtomicUsize::new(0));
        install_pins_restart_hooks(
            store_root,
            PinsRestartHooks {
                before_pin_write: Box::new(|| Box::pin(async { Ok(()) })),
                before_reply: Box::new({
                    let pin_replies = pin_replies.clone();
                    move || {
                        let first = first_reply.lock().unwrap().take();
                        pin_replies.fetch_add(1, Ordering::SeqCst);
                        let followup_applied = followup_applied.clone();
                        Box::pin(async move {
                            if let Some((started, release)) = first {
                                started.send(()).unwrap();
                                tokio::time::timeout(WAIT, release).await.unwrap().unwrap();
                            } else {
                                followup_applied.send(()).unwrap();
                            }
                            Ok(())
                        })
                    }
                }),
                before_debounced_save: Box::new(|_| {}),
                after_debounced_save: Box::new(|| {}),
                ingress_waiting: Box::new(|| {}),
                ledger_job: None,
                ledger_joining: None,
                teardown_started: Box::new({
                    let teardowns = teardowns.clone();
                    move || {
                        teardowns.fetch_add(1, Ordering::SeqCst);
                    }
                }),
                writer_waiting: Box::new(|| {}),
                before_final_save: Box::new({
                    let final_saves = final_saves.clone();
                    move || {
                        final_saves.fetch_add(1, Ordering::SeqCst);
                    }
                }),
            },
        );
        checkpoint("submitting the Weekly unpin with its acknowledgement held");
        toggle_scheduled_pin(&mut runner, WEEKLY);
        checkpoint("queuing the Morning unpin behind the held Weekly reply");
        toggle_scheduled_pin(&mut runner, MORNING);
        reply_held.recv_timeout(WAIT).unwrap();
        checkpoint("expiring the sidebar acknowledgement timer");
        runner.session().advance_pin_ack_clock = Some(Duration::from_secs(21));
        let error = runner.act(&Action::Restart, &mut timing).unwrap_err();
        assert!(error.contains("Sidebar write was not confirmed"), "{error}");
        assert!(rejecting_owner.same_engine(&runner.session().restart_owner()));
        assert!(InstanceLock::holder(scratch.data()).is_some());
        assert_eq!(teardowns.load(Ordering::SeqCst), 2);
        assert_eq!(final_saves.load(Ordering::SeqCst), 3);
        // The timer redraw can change the row positions. The driver still
        // holds the frame from before the drain until it settles again.
        checkpoint("capturing the outline after the timeout cleared the optimistic edits");
        runner.session().settle();
        checkpoint("submitting the Morning unpin again after deadline refusal");
        toggle_scheduled_pin(&mut runner, MORNING);
        assert_eq!(pin_replies.load(Ordering::SeqCst), 1);
        release_reply.send(()).unwrap();
        let started = std::time::Instant::now();
        while followup_confirmed.try_recv().is_err() {
            assert!(started.elapsed() < WAIT, "new edit did not reach the engine");
            runner.session().settle();
        }
        assert_eq!(pin_replies.load(Ordering::SeqCst), 2);
        let prefs: SidebarPreferencesState = runtime.block_on(async {
            let mut watch = rejecting_owner
                .rpc()
                .subscribe(methods::WATCH_SIDEBAR_PREFERENCES, serde_json::json!({}))
                .await
                .unwrap();
            let frame = tokio::time::timeout(WAIT, watch.recv())
                .await
                .unwrap()
                .unwrap();
            serde_json::from_value(frame).unwrap()
        });
        assert!(prefs.scheduled_pinned_task_ids.is_empty());
        // Retry the refused restart without another edit. The prior timeout
        // was reported, and the accepted follow-up still needs its reply.
        checkpoint("restarting after a refused drain and verifying the reopened rows");
        runner.act(&Action::Restart, &mut timing).unwrap();
        assert!(!rejecting_owner.same_engine(&runner.session().restart_owner()));
        assert_eq!(teardowns.load(Ordering::SeqCst), 3);
        assert_eq!(final_saves.load(Ordering::SeqCst), 4);
        collapse_scheduled_with_pins_visible(&mut runner);
        for row in [WEEKLY, MORNING] {
            runner
                .expect(
                    &Expect {
                        not_visible: Some(row.into()),
                        ..Expect::default()
                    },
                    &timing,
                )
                .unwrap();
        }
        checkpoint("dropping the fixture");
    }

    fn toggle_scheduled_pin(runner: &mut Runner<'_>, row: &str) {
        open_scheduled_pin_menu(runner, row);
        runner
            .session()
            .click(PIN_MENU_ACTION)
            .unwrap_or_else(|error| panic!("toggling the pin for {row}: {error}"));
    }

    fn open_scheduled_pin_menu(runner: &mut Runner<'_>, row: &str) {
        let timing = Timing::default();
        // The exiting popup still consumes mouse-down. Wait for it to
        // unmount before sending the next right-click to the sidebar.
        runner
            .expect(
                &Expect {
                    visible: Some(row.into()),
                    not_visible: Some(PIN_MENU_ACTION.into()),
                    ..Expect::default()
                },
                &timing,
            )
            .unwrap_or_else(|error| panic!("before right-clicking {row}: {error}"));
        runner
            .session()
            .right_click(row)
            .unwrap_or_else(|error| panic!("right-clicking {row}: {error}"));
        runner
            .expect(
                &Expect {
                    visible: Some(PIN_MENU_ACTION.into()),
                    ..Expect::default()
                },
                &timing,
            )
            .unwrap_or_else(|error| panic!("opening the pin menu for {row}: {error}"));
    }

    fn collapse_scheduled_with_pins_visible(runner: &mut Runner<'_>) {
        let session = runner.session();
        session.key("mod-,").unwrap();
        session.click("#settings-nav-Appearance").unwrap();
        session.scroll("#appearance-page", 0.0, -1000.0).unwrap();
        session.click("#pinned-always-visible-toggle-off").unwrap();
        session.click("#settings-back").unwrap();
        session.click("#outline-disclosure-scheduled").unwrap();
    }

    #[test]
    fn scale_requires_a_shape() {
        assert!(
            validate_preset("scale", false)
                .unwrap_err()
                .contains("requires")
        );
        assert!(validate_preset("scale", true).is_ok());
    }

    #[test]
    fn handoff_directives_preset_is_accepted() {
        assert!(validate_preset("handoff-directives", false).is_ok());
        let shipped = Scenario::parse(
            include_str!("../scenarios/handoff-directives.yaml"),
            "handoff-directives",
        )
        .unwrap();
        assert_eq!(shipped.world.preset, "handoff-directives");
        let criteria: Vec<_> = shipped
            .steps
            .iter()
            .filter_map(|step| step.criterion.as_deref())
            .collect();
        let expected: Vec<String> = (1..=10).map(|n| format!("handoff-directives.{n}")).collect();
        assert_eq!(criteria, expected);
    }

    #[test]
    fn invalid_scale_shape_fails_before_scratch_or_output() {
        let dir = tempfile::tempdir().unwrap();
        let shape = dir.path().join("shape.json");
        std::fs::write(&shape, b"{}").unwrap();
        let scenario = dir.path().join("scenario.yaml");
        std::fs::write(&scenario, format!("world: {{ preset: scale, shape: '{}' }}\nsteps:\n  - settle\n", shape.display())).unwrap();
        let out = dir.path().join("output");
        assert!(launch(&std::env::current_exe().unwrap(), dir.path(), &scenario, &out, false).is_err());
        assert!(!out.exists());
    }

    const GOOD: &str = r##"
world: { preset: small, seed: 7, mock: approval }
screenshot: on-fail
steps:
  - open: { chat: "Review the workspace" }
  - expect: { visible: "#composer-input", focused: true }
  - type: { into: "#composer-input", text: "run the tests" }
  - key: "enter"
  - key: "cmd-k"
  - hover: "#composer-input"
  - scroll: { at: "#transcript-region", dy: -300 }
  - settle: idle
  - reset
  - expect:
      text: "Locked in"
      within: "#transcript-region"
      bounds: { "#composer-surface": { bottom_edge_within: [0, 60] } }
      perf: { max_draws: 24, max_draw_ms: 400 }
"##;

    fn err(yaml: &str) -> String {
        Scenario::parse(yaml, "t").unwrap_err()
    }

    #[test]
    fn bounds_inside_needs_the_region_wholly_within_the_other() {
        let frame = Frame {
            loose_bounds: vec![
                ("card".into(), [10.0, 10.0, 300.0, 200.0]),
                ("button".into(), [20.0, 170.0, 80.0, 24.0]),
                ("clipped".into(), [20.0, 200.0, 80.0, 24.0]),
            ],
            viewport: (1200.0, 800.0),
            ..Frame::default()
        };
        let expect = |yaml: &str| {
            let s = Scenario::parse(&format!("steps:\n  - expect:\n      bounds: {yaml}\n"), "t").unwrap();
            let Action::Expect(e) = &s.steps[0].action else {
                panic!("expect")
            };
            check_frame(&frame, e)
        };
        assert!(expect("{ button: { inside: \"#card\" }, card: { height_within: [0, 200] } }").is_ok());
        assert!(matches!(
            expect("{ clipped: { inside: \"#card\" } }"),
            Err(CheckError::Unmet(why)) if why.contains("is not inside #card")
        ));
        assert!(matches!(
            expect("{ button: { inside: \"#gone\" } }"),
            Err(CheckError::Unmet(why)) if why.contains("not visible")
        ));
    }

    #[test]
    fn parses_right_click_and_restart() {
        let s = Scenario::parse(
            "steps:\n  - right_click: \"#row\"\n  - restart\n  - restart:\n",
            "t",
        )
        .unwrap();
        assert_eq!(s.steps[0].action, Action::RightClick("#row".into()));
        assert_eq!(s.steps[1].action, Action::Restart);
        assert_eq!(s.steps[2].action, Action::Restart);
        assert!(err("steps:\n  - restart: now\n").contains("no arguments"));
    }

    #[test]
    fn parses_every_step_kind() {
        let s = Scenario::parse(GOOD, "t").unwrap();
        assert_eq!(
            s.world,
            World {
                preset: "small".into(),
                seed: 7,
                mock: Some("approval".into()),
                shape: None
            }
        );
        assert_eq!(s.screenshot, Screenshot::OnFail);
        assert_eq!(s.steps.len(), 10);
        assert_eq!(
            s.steps[0].action,
            Action::Open {
                chat: "Review the workspace".into()
            }
        );
        assert_eq!(s.steps[4].action, Action::Key("cmd-k".into()));
        assert_eq!(
            s.steps[6].action,
            Action::Scroll {
                at: "#transcript-region".into(),
                dx: 0.0,
                dy: -300.0
            }
        );
        assert_eq!(s.steps[7].action, Action::Settle(Settle::Idle));
        assert_eq!(s.steps[8].action, Action::Reset);
        let Action::Expect(e) = &s.steps[9].action else {
            panic!("expect")
        };
        assert_eq!(
            e.bounds["#composer-surface"].bottom_edge_within,
            Some([0.0, 60.0])
        );
        assert_eq!(e.perf.as_ref().unwrap().max_draws, Some(24));
        assert_eq!(s.name, "t");
    }

    #[test]
    fn defaults_apply() {
        let s = Scenario::parse("steps:\n  - settle\n", "x").unwrap();
        assert_eq!(s.world, World::default());
        assert_eq!(s.screenshot, Screenshot::OnFail);
    }

    #[test]
    fn bad_yaml_is_an_error() {
        assert!(err("steps: [unclosed").starts_with("invalid scenario:"));
        assert!(err("just a string").starts_with("invalid scenario:"));
        assert!(err("steps: {a: 1}").starts_with("invalid scenario:"));
        assert!(err("steps: []").contains("`steps` is empty"));
        assert!(err("world: {seed: 1}").contains("steps"));
    }

    #[test]
    fn unknown_keys_and_values_are_errors() {
        assert!(err("stepz: []\nsteps: [reset]").contains("stepz"));
        assert!(err("world: {preset: huge}\nsteps: [reset]").contains("unknown preset"));
        assert!(err("world: {mock: nope}\nsteps: [reset]").contains("unknown mock"));
        assert!(err("screenshot: sometimes\nsteps: [reset]").contains("sometimes"));
        assert!(err("world: {colour: red}\nsteps: [reset]").contains("colour"));
    }

    #[test]
    fn captures_acceptance_metadata_and_rejects_seeded_view_state() {
        let s = Scenario::parse(r##"
world: {preset: scheduled-pins}
screenshot: every-step
steps:
  - expect: {visible: "#scheduled"}
    criterion: F1.1
    caption: Scheduled is visible in Overview.
"##, "scheduled-pins").unwrap();
        assert_eq!(s.steps[0].criterion.as_deref(), Some("F1.1"));
        assert_eq!(s.steps[0].caption.as_deref(), Some("Scheduled is visible in Overview."));
        assert!(matches!(s.steps[0].action, Action::Expect(_)));
        for key in ["tab", "route", "collapsed", "selection"] {
            assert!(err(&format!("world: {{{key}: x}}\nsteps: [reset]")).contains(key));
        }
    }

    #[test]
    fn unknown_steps_name_the_step_and_the_known_ones() {
        let e = err("steps:\n  - reset\n  - tap: \"#x\"\n");
        assert!(e.starts_with("step 2: unknown step \"tap\""), "{e}");
        assert!(e.contains("known steps: open, click"), "{e}");
        assert!(err("steps: [dance]").contains("unknown step \"dance\""));
    }

    #[test]
    fn malformed_steps_are_errors() {
        assert!(err("steps:\n  - {click: \"#a\", hover: \"#b\"}").contains("exactly one key"));
        assert!(err("steps:\n  - click: 3").contains("takes a string"));
        assert!(err("steps:\n  - type: {into: \"#a\"}").contains("text"));
        assert!(err("steps:\n  - type: {into: \"#a\", text: x, extra: 1}").contains("extra"));
        assert!(err("steps:\n  - scroll: {at: \"#a\"}").contains("both zero"));
        assert!(err("steps:\n  - settle: later").contains("`settle` takes"));
        assert!(err("steps:\n  - reset: 1").contains("no arguments"));
        assert!(err("steps:\n  - open: {chat: 'a\"b'}").contains("double quote"));
        assert!(err("steps:\n  - [1, 2]").contains("a step is a mapping"));
    }

    #[test]
    fn expect_must_make_sense() {
        assert!(err("steps:\n  - expect: {}").contains("no checks"));
        assert!(err("steps:\n  - expect: {focused: true}").contains("no checks"));
        assert!(err("steps:\n  - expect: {text: a, focused: true}").contains("need `visible`"));
        assert!(
            err("steps:\n  - expect: {visible: \"#a\", within: \"#b\"}").contains("`within` needs")
        );
        assert!(err("steps:\n  - expect: {perf: {}}").contains("max_draws or max_draw_ms"));
        assert!(err("steps:\n  - expect: {visible: \"#a\", bogus: 1}").contains("bogus"));
        assert!(err("steps:\n  - expect: {bounds: {\"#a\": {middle: [0, 1]}}}").contains("middle"));
    }

    #[test]
    fn perf_check_excludes_animated_draws() {
        let t = Timing {
            draws: 30,
            animated: 10,
            draw_ms: 50.0,
            ..Timing::default()
        };
        assert!(
            check_perf(
                &Perf {
                    max_draws: Some(20),
                    max_draw_ms: Some(100.0)
                },
                &t
            )
            .is_ok()
        );
        assert!(
            check_perf(
                &Perf {
                    max_draws: Some(19),
                    max_draw_ms: None
                },
                &t
            )
            .unwrap_err()
            .contains("20 draws")
        );
        assert!(
            check_perf(
                &Perf {
                    max_draws: None,
                    max_draw_ms: Some(10.0)
                },
                &t
            )
            .unwrap_err()
            .contains("draw time")
        );
    }

    #[test]
    fn scenario_files_lists_only_yaml() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["b.yaml", "a.yml", "c.txt"] {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        let names: Vec<String> = scenario_files(dir.path())
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["a.yml", "b.yaml"]);
    }
}
