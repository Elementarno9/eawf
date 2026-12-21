//! The status line: the rows `eawf-hook statusline` draws from the Claude
//! Code payload on standard input, the hook health log and the instance,
//! and the acknowledgement that clears the hooks segment.
//!
//! The drawing is the 0.7.2 renderer's, byte for byte: line 1 as filled
//! segments joined by chained separators, a spacer row, then one meter row
//! per window on a fixed column grid. The renderer opens no socket, starts
//! no process and reads only the payload, the environment, the Claude Code
//! settings files and the health files of the main checkout.

use std::fs;
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use eawf_layout::{Class, Env, Repo, RuntimeKind, User, private_file_options};
use serde_json::{Map, Value, json};

use crate::{catalogue, health, probe};

/// The first argument that selects the status line.
pub const VERB: &str = "statusline";

/// The first argument that acknowledges the hook failures the hooks
/// segment counts; `eawf hook health ack` runs it.
pub const ACK_VERB: &str = "health-ack";

/// The acknowledgement's file name in the hooks folder.
const ACK_FILE: &str = "ack.json";

/// The `hook` of the rows the hub probe writes; the hub state is not a
/// hook failure, so the hooks segment leaves them out.
const HUB_HOOK: &str = "hub";

/// How far back the hooks segment counts failures, in seconds.
const HOOKS_WINDOW: f64 = 86_400.0;

/// The most rows the hooks segment counts; from here it shows `99+`.
const HOOKS_MAX: u32 = 100;

/// The hooks count from which the segment takes the alert fill.
const HOOKS_ALERT_FROM: u32 = 10;

/// The cells the host indents each row by, taken off `COLUMNS`.
const HOST_INDENT: usize = 2;

/// The bar cells of a meter row before any shrink.
const BAR_WIDTH: usize = 20;

/// The narrowest bar a meter row draws.
const MIN_BAR: usize = 10;

const COST_LABEL: &str = "API-equivalent";
const COST_LABEL_NARROW: &str = "API-eq";
const PLAIN_SEPARATOR: &str = " | ";
const RESET: &str = "\x1b[0m";
const DEFAULT_BG: &str = "49";
const ELLIPSIS: char = '\u{2026}';
const BAR_PARTIAL: [&str; 7] = [
    "\u{258f}", "\u{258e}", "\u{258d}", "\u{258c}", "\u{258b}", "\u{258a}", "\u{2589}",
];
const CALM_BELOW: f64 = 0.5;
const CAUTION_BELOW: f64 = 0.8;
/// Pace within this many points either way prints `~`: the host reports
/// whole percents, so a few points off an even spend is noise.
const ON_PACE: i64 = 3;
const FAR_OVER: i64 = 11;
const LIMIT_DANGER_FROM: f64 = 0.9;
const LABEL_CELLS: usize = 3;
const PERCENT_CELLS: usize = 4;
const PACE_CELLS: usize = 5;
/// The cells of a meter row around its bar up to where the detail starts:
/// label, percent and pace, and the four spaces between the five fields.
const GRID_CELLS: usize = LABEL_CELLS + PERCENT_CELLS + PACE_CELLS + 4;
const BOLD: &str = "1";
const DIM: &str = "2";
const DEFAULT_FG: &str = "39";
const UNDER_FG: &str = "32";
const OVER_FG: &str = "33";
const FAR_OVER_FG: &str = "31";
/// The 16-colour backgrounds a terminal palette draws dark; text on them
/// reads in white, on the rest in black.
const DARK_FILLS: [&str; 5] = ["40", "41", "44", "45", "100"];
/// The relative luminance at which black and white stand out equally.
const EVEN_CONTRAST: f64 = 0.179;
/// Unix seconds this large lie past the year 5000, while Unix
/// milliseconds pass it in 1973, so a timestamp from here up is read as
/// milliseconds.
const MILLISECONDS_FROM: f64 = 100_000_000_000.0;
/// Below this expected share a window has barely started, so the pace
/// prints as even.
const SETTLING_PERCENT: f64 = 2.0;
/// The Unix seconds of 0001-01-01 and of the end of 9999, the range a
/// reset time may lie in.
const TIME_MIN: f64 = -62_135_596_800.0;
const TIME_MAX: f64 = 253_402_300_799.0;

// ---------------------------------------------------------------- style

/// The glyphs separators and bars are drawn with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Glyphs {
    /// The Powerline arrow of a Nerd Font.
    Nerd,
    /// A half block.
    Unicode,
    /// ASCII only: no separator glyph, no eighth cell.
    Ascii,
}

impl Glyphs {
    fn parse(name: &str) -> Option<Self> {
        match name {
            "nerd" => Some(Self::Nerd),
            "unicode" => Some(Self::Unicode),
            "ascii" => Some(Self::Ascii),
            _ => None,
        }
    }

    const fn separator(self) -> &'static str {
        match self {
            Self::Nerd => "\u{e0b0}",
            Self::Unicode => "\u{258c}",
            Self::Ascii => "",
        }
    }

    const fn full(self) -> &'static str {
        match self {
            Self::Nerd | Self::Unicode => "\u{2588}",
            Self::Ascii => "#",
        }
    }

    const fn track(self) -> &'static str {
        match self {
            Self::Nerd | Self::Unicode => "\u{2591}",
            Self::Ascii => ".",
        }
    }

    const fn marker(self) -> &'static str {
        match self {
            Self::Nerd | Self::Unicode => "\u{2502}",
            Self::Ascii => "|",
        }
    }
}

/// One colour per role. A fill is an SGR background code or `#rrggbb`;
/// `ink` is an SGR foreground code or `#rrggbb`, or `None` for white or
/// black per fill, whichever stands out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Theme {
    ink: Option<&'static str>,
    model: &'static str,
    project: &'static str,
    active_time: &'static str,
    cost: &'static str,
    /// The MCP and instance segments.
    mcp: &'static str,
    warn: &'static str,
    alert: &'static str,
    track: &'static str,
    calm: &'static str,
    caution: &'static str,
    danger: &'static str,
    under: &'static str,
}

const ANSI: Theme = Theme {
    ink: None,
    model: "45",
    project: "44",
    active_time: "46",
    cost: "42",
    mcp: "47",
    warn: "43",
    alert: "41",
    track: "100",
    calm: "46",
    caution: "43",
    danger: "41",
    under: "42",
};

const LATTE: Theme = Theme {
    ink: Some("#eff1f5"),
    model: "#8839ef",
    project: "#1e66f5",
    active_time: "#179299",
    cost: "#40a02b",
    mcp: "#04a5e5",
    warn: "#fe640b",
    alert: "#d20f39",
    track: "#acb0be",
    calm: "#179299",
    caution: "#df8e1d",
    danger: "#d20f39",
    under: "#40a02b",
};

const FRAPPE: Theme = Theme {
    ink: Some("#232634"),
    model: "#ca9ee6",
    project: "#8caaee",
    active_time: "#81c8be",
    cost: "#a6d189",
    mcp: "#99d1db",
    warn: "#ef9f76",
    alert: "#e78284",
    track: "#626880",
    calm: "#81c8be",
    caution: "#e5c890",
    danger: "#e78284",
    under: "#a6d189",
};

const MACCHIATO: Theme = Theme {
    ink: Some("#181926"),
    model: "#c6a0f6",
    project: "#8aadf4",
    active_time: "#8bd5ca",
    cost: "#a6da95",
    mcp: "#91d7e3",
    warn: "#f5a97f",
    alert: "#ed8796",
    track: "#5b6078",
    calm: "#8bd5ca",
    caution: "#eed49f",
    danger: "#ed8796",
    under: "#a6da95",
};

const MOCHA: Theme = Theme {
    ink: Some("#11111b"),
    model: "#cba6f7",
    project: "#89b4fa",
    active_time: "#94e2d5",
    cost: "#a6e3a1",
    mcp: "#89dceb",
    warn: "#fab387",
    alert: "#f38ba8",
    track: "#585b70",
    calm: "#94e2d5",
    caution: "#f9e2af",
    danger: "#f38ba8",
    under: "#a6e3a1",
};

/// The theme a name selects: `Some(None)` for `none`, `None` for a name
/// that is no theme.
fn theme_named(name: &str) -> Option<Option<Theme>> {
    match name {
        "none" => Some(None),
        "ansi" => Some(Some(ANSI)),
        "catppuccin-latte" | "light" => Some(Some(LATTE)),
        "catppuccin-frappe" => Some(Some(FRAPPE)),
        "catppuccin-macchiato" => Some(Some(MACCHIATO)),
        "catppuccin-mocha" | "dark" => Some(Some(MOCHA)),
        _ => None,
    }
}

/// How one render draws.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Style {
    /// The colours; `None` draws without any escape sequence.
    pub theme: Option<Theme>,
    /// The separator and bar glyphs.
    pub glyphs: Glyphs,
}

impl Style {
    /// Resolves the style from the environment, `var` returning a
    /// variable that is set and not empty. The theme: `none` under
    /// `NO_COLOR`, else the theme `EAWF_STATUSLINE_THEME` names, else
    /// `ansi`. The glyphs: `ascii` under `TERM=linux` or a locale that is
    /// not UTF-8, else the set `EAWF_STATUSLINE_GLYPHS` names, else
    /// `nerd`.
    pub fn from_vars(var: impl Fn(&str) -> Option<String>) -> Self {
        let theme = if var("NO_COLOR").is_some() {
            None
        } else {
            var("EAWF_STATUSLINE_THEME")
                .and_then(|name| theme_named(&name))
                .unwrap_or(Some(ANSI))
        };
        let forced_ascii = var("TERM").as_deref() == Some("linux") || !utf8_locale(&var);
        let glyphs = if forced_ascii {
            Glyphs::Ascii
        } else {
            var("EAWF_STATUSLINE_GLYPHS")
                .and_then(|name| Glyphs::parse(&name))
                .unwrap_or(Glyphs::Nerd)
        };
        Self { theme, glyphs }
    }
}

/// Whether the first locale variable that is set names UTF-8; with none
/// set, no encoding is stated and the answer is yes.
fn utf8_locale(var: &impl Fn(&str) -> Option<String>) -> bool {
    ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .find_map(|name| var(name))
        .is_none_or(|value| value.to_lowercase().replace('-', "").contains("utf8"))
}

// ------------------------------------------------------------- segments

/// The producer of a line-1 segment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Module {
    Model,
    Instance,
    Project,
    ActiveTime,
    Cost,
    /// Drawn and dropped as the 0.7.2 renderer does; no source of this
    /// release states MCP health.
    Mcp,
    Hooks,
}

/// Line-1 segments in the order they are dropped when the row is too
/// wide; model and cost are never dropped, only clipped.
const DROP_ORDER: [Module; 5] = [
    Module::Mcp,
    Module::ActiveTime,
    Module::Project,
    Module::Hooks,
    Module::Instance,
];

/// What a segment's status claims, which decides its fill.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// No claim: the module's own fill.
    Stated,
    /// The warn fill.
    Warn,
    /// The alert fill.
    Alert,
}

/// One line-1 segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub module: Module,
    pub text: String,
    pub status: Status,
}

impl Segment {
    fn stated(module: Module, text: String) -> Self {
        Self {
            module,
            text,
            status: Status::Stated,
        }
    }
}

/// What line 1 shows beyond the payload.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Context {
    /// The instance serving a managed repository, when it is not
    /// `default`.
    pub instance: Option<String>,
    /// The hook failures the hooks segment counts, at most [`HOOKS_MAX`].
    pub hooks_failed: u32,
}

/// The line-1 segments of `payload` and `context`, in display order.
pub fn segments(payload: &Map<String, Value>, context: &Context) -> Vec<Segment> {
    let mut segments = Vec::new();
    if let Some(model) = model_label(payload) {
        segments.push(Segment::stated(Module::Model, model.to_owned()));
    }
    if let Some(instance) = &context.instance {
        segments.push(Segment::stated(Module::Instance, instance.clone()));
    }
    if let Some(project) = project_name(payload) {
        segments.push(Segment::stated(Module::Project, project));
    }
    let cost = payload.get("cost").and_then(Value::as_object);
    let number = |keys: &[&str]| cost.and_then(|block| first_count(block, keys));
    if let Some(total) = number(&["total_duration_ms"]).filter(|total| *total > 0) {
        segments.push(Segment::stated(
            Module::ActiveTime,
            active_time(total, number(&["api_duration_ms", "total_api_duration_ms"])),
        ));
    }
    if let Some(usd) = cost.and_then(|block| first_amount(block, &["cost_usd", "total_cost_usd"])) {
        segments.push(Segment::stated(
            Module::Cost,
            format!("${usd:.2} {COST_LABEL}"),
        ));
    }
    if context.hooks_failed > 0 {
        segments.push(hooks_segment(context.hooks_failed));
    }
    segments
}

/// `model` as a string, else its `display_name`, `id` or `name`.
fn model_label(payload: &Map<String, Value>) -> Option<&str> {
    match payload.get("model")? {
        Value::String(name) => Some(name.as_str()).filter(|name| !name.is_empty()),
        Value::Object(model) => ["display_name", "id", "name"]
            .iter()
            .find_map(|key| model.get(*key)?.as_str().filter(|name| !name.is_empty())),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::Array(_) => None,
    }
}

/// The last component of `workspace.project_dir`.
fn project_name(payload: &Map<String, Value>) -> Option<String> {
    let dir = payload.get("workspace")?.get("project_dir")?.as_str()?;
    let name = Path::new(dir).file_name()?.to_string_lossy().into_owned();
    (!name.is_empty()).then_some(name)
}

/// The first of `keys` holding a non-negative JSON integer.
fn first_count(block: &Map<String, Value>, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|key| block.get(*key)?.as_u64())
}

/// The first of `keys` holding a non-negative JSON number.
fn first_amount(block: &Map<String, Value>, keys: &[&str]) -> Option<f64> {
    keys.iter()
        .find_map(|key| block.get(*key)?.as_f64().filter(|value| *value >= 0.0))
}

/// `<wall>`, then ` · <share>% active` from a minute on when the API time
/// is known.
fn active_time(total_ms: u64, api_ms: Option<u64>) -> String {
    let minutes = total_ms / 60_000;
    let (hours, minutes) = (minutes / 60, minutes % 60);
    let wall = if hours > 0 {
        format!("{hours}h{minutes:02}m")
    } else {
        format!("{minutes}m")
    };
    match api_ms {
        Some(api) if total_ms >= 60_000 => {
            let share = round_half_up(100.0 * to_f64(api) / to_f64(total_ms)).min(100);
            format!("{wall} \u{b7} {share}% active")
        }
        _ => wall,
    }
}

/// `hooks!N`, `hooks!99+` from [`HOOKS_MAX`]; warn below
/// [`HOOKS_ALERT_FROM`], alert from it.
fn hooks_segment(count: u32) -> Segment {
    let text = if count >= HOOKS_MAX {
        "hooks!99+".to_owned()
    } else {
        format!("hooks!{count}")
    };
    let status = if count >= HOOKS_ALERT_FROM {
        Status::Alert
    } else {
        Status::Warn
    };
    Segment {
        module: Module::Hooks,
        text,
        status,
    }
}

// ----------------------------------------------------------------- bars

/// One meter row: a window's used share and what qualifies it.
#[derive(Debug, Clone, PartialEq)]
pub struct Bar {
    label: &'static str,
    /// The used fraction in `[0, 1]`.
    ratio: f64,
    /// The text after the pace column.
    detail: Option<String>,
    /// Points the used share runs ahead of an even spend.
    pace: Option<i64>,
    /// The share in percent an even spend would have used by now.
    expected: Option<f64>,
    /// The percent of the context's last call read from cache.
    cache_share: Option<i64>,
}

impl Bar {
    fn percent(&self) -> i64 {
        round_half_up(self.ratio * 100.0)
    }
}

/// The `ctx`, `5h` and `7d` rows `payload` states, at `now` in Unix
/// seconds.
pub fn bars(payload: &Map<String, Value>, now: f64) -> Vec<Bar> {
    let mut bars: Vec<Bar> = context_bar(payload).into_iter().collect();
    let Some(block) = payload.get("rate_limits").and_then(Value::as_object) else {
        return bars;
    };
    for (key, label, length) in [
        ("five_hour", "5h", 18_000.0),
        ("seven_day", "7d", 604_800.0),
    ] {
        let Some(window) = block.get(key).and_then(Value::as_object) else {
            continue;
        };
        let Some(used) = used_percent(window) else {
            continue;
        };
        let ratio = used / 100.0;
        let Some(reset) = window.get("resets_at").and_then(reset_seconds) else {
            bars.push(Bar {
                label,
                ratio,
                detail: None,
                pace: None,
                expected: None,
                cache_share: None,
            });
            continue;
        };
        let remaining = reset - now;
        let expected = 100.0 * (length - remaining).clamp(0.0, length) / length;
        let pace = if remaining <= 0.0 || remaining > length || expected < SETTLING_PERCENT {
            0
        } else {
            round_half_up(used - expected)
        };
        bars.push(Bar {
            label,
            ratio,
            detail: Some(countdown(remaining.max(0.0))),
            pace: Some(pace),
            expected: Some(expected),
            cache_share: None,
        });
    }
    bars
}

/// The `ctx` row: the input classes of the last call over the window.
fn context_bar(payload: &Map<String, Value>) -> Option<Bar> {
    let window = payload.get("context_window")?;
    let size = window
        .get("context_window_size")?
        .as_u64()
        .filter(|size| *size > 0)?;
    let usage = window.get("current_usage")?;
    let count = |key: &str| usage.get(key).and_then(Value::as_u64);
    let cache_read = count("cache_read_input_tokens")?;
    let used = count("input_tokens")? + count("cache_creation_input_tokens")? + cache_read;
    Some(Bar {
        label: "ctx",
        ratio: (to_f64(used) / to_f64(size)).min(1.0),
        detail: Some(format!("{}/{}", tokens(used), tokens(size))),
        pace: None,
        expected: None,
        cache_share: (used > 0).then(|| round_half_up(100.0 * to_f64(cache_read) / to_f64(used))),
    })
}

/// `used_percentage` in 0 to 100, else `utilization` in 0 to 1 as percent.
fn used_percent(window: &Map<String, Value>) -> Option<f64> {
    let number = |key: &str| window.get(key).and_then(Value::as_f64);
    number("used_percentage")
        .filter(|percent| (0.0..=100.0).contains(percent))
        .or_else(|| {
            number("utilization")
                .filter(|ratio| (0.0..=1.0).contains(ratio))
                .map(|ratio| ratio * 100.0)
        })
}

/// A `resets_at` value as Unix seconds: a number from [`MILLISECONDS_FROM`]
/// is milliseconds, a smaller one seconds, a string ISO-8601 with no
/// offset meaning UTC; anything else is unknown.
fn reset_seconds(raw: &Value) -> Option<f64> {
    match raw {
        Value::Number(number) => {
            let raw = number.as_f64()?;
            let seconds = if raw >= MILLISECONDS_FROM {
                raw / 1000.0
            } else {
                raw
            };
            (TIME_MIN..=TIME_MAX).contains(&seconds).then_some(seconds)
        }
        Value::String(text) => iso_seconds(text),
        Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_) => None,
    }
}

/// `<d>d<h>h`, `<h>h<mm>m` or `<m>m`; part of a minute is dropped.
fn countdown(seconds: f64) -> String {
    let minutes = whole(seconds / 60.0);
    let (days, rest) = (minutes / 1440, minutes % 1440);
    let (hours, minutes) = (rest / 60, rest % 60);
    if days > 0 {
        format!("{days}d{hours}h")
    } else if hours > 0 {
        format!("{hours}h{minutes:02}m")
    } else {
        format!("{minutes}m")
    }
}

/// `950`, `64K` or `1.0M`.
fn tokens(count: u64) -> String {
    if count < 1_000 {
        return count.to_string();
    }
    let thousands = whole(to_f64(count) / 1_000.0 + 0.5);
    if thousands < 1_000 {
        format!("{thousands}K")
    } else {
        format!("{:.1}M", to_f64(count) / 1_000_000.0)
    }
}

// ------------------------------------------------------------- numbers

/// `value` rounded to the nearest whole number, halves away from zero.
fn round_half_up(value: f64) -> i64 {
    let magnitude = whole(value.abs() + 0.5);
    if value < 0.0 { -magnitude } else { magnitude }
}

/// The whole part of a non-negative `value`, as Python's `int` takes it.
fn whole(value: f64) -> i64 {
    value.trunc() as i64
}

const fn to_f64(value: u64) -> f64 {
    value as f64
}

/// The Unix seconds of an ISO-8601 date or date and time: `YYYY-MM-DD`,
/// then `T` or a space and `HH:MM[:SS[.fraction]]`, then `Z` or an offset
/// `±HH[:MM]`; no offset means UTC.
fn iso_seconds(text: &str) -> Option<f64> {
    let bytes = text.as_bytes();
    let digits = |from: usize, len: usize| -> Option<i64> {
        let part = bytes.get(from..from + len)?;
        part.iter()
            .all(u8::is_ascii_digit)
            .then(|| std::str::from_utf8(part).ok()?.parse().ok())?
    };
    let (year, month, day) = (digits(0, 4)?, digits(5, 2)?, digits(8, 2)?);
    if bytes.get(4) != Some(&b'-') || bytes.get(7) != Some(&b'-') {
        return None;
    }
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) {
        return None;
    }
    let days = eawf_layout::civil::days_from_civil(year, month, day);
    let date_seconds = days * 86_400;
    if bytes.len() == 10 {
        return Some(int_f64(date_seconds));
    }
    if !matches!(bytes.get(10), Some(b'T' | b' ')) || bytes.get(13) != Some(&b':') {
        return None;
    }
    let (hour, minute) = (digits(11, 2)?, digits(14, 2)?);
    let mut at = 16;
    let mut second = 0.0;
    if bytes.get(at) == Some(&b':') {
        second = int_f64(digits(at + 1, 2)?);
        at += 3;
        if bytes.get(at) == Some(&b'.') {
            let end = bytes[at + 1..]
                .iter()
                .position(|byte| !byte.is_ascii_digit())
                .map_or(bytes.len(), |len| at + 1 + len);
            if end == at + 1 {
                return None;
            }
            second += text.get(at..end)?.parse::<f64>().ok()?;
            at = end;
        }
    }
    if hour > 23 || minute > 59 || second >= 60.0 {
        return None;
    }
    let offset = match &text[at..] {
        "" | "Z" | "z" => 0,
        zone => {
            let sign = match zone.as_bytes()[0] {
                b'+' => 1,
                b'-' => -1,
                _ => return None,
            };
            let rest = zone[1..].replace(':', "");
            if !rest.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            let (hours, minutes) = match rest.len() {
                2 => (rest.parse::<i64>().ok()?, 0),
                4 => (rest[..2].parse().ok()?, rest[2..].parse().ok()?),
                _ => return None,
            };
            if hours > 23 || minutes > 59 {
                return None;
            }
            sign * (hours * 3600 + minutes * 60)
        }
    };
    Some(int_f64(date_seconds + hour * 3600 + minute * 60 - offset) + second)
}

const fn int_f64(value: i64) -> f64 {
    value as f64
}

const fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

// ------------------------------------------------------------- drawing

/// The text width of `text` in terminal cells, escapes left out: wide
/// East Asian characters take two, combining marks none.
fn cells(text: &str) -> usize {
    let mut total = 0;
    let mut chars = text.chars();
    while let Some(char) = chars.next() {
        if char == '\x1b' {
            // An SGR escape: `ESC [ <digits and ;> m`.
            for next in chars.by_ref() {
                if next == 'm' {
                    break;
                }
            }
            continue;
        }
        total += char_cells(char);
    }
    total
}

fn char_cells(char: char) -> usize {
    if is_combining(char) {
        0
    } else if is_wide(char) {
        2
    } else {
        1
    }
}

/// Whether `char` is a combining mark of the common blocks.
fn is_combining(char: char) -> bool {
    matches!(char,
        '\u{0300}'..='\u{036f}'
        | '\u{0483}'..='\u{0489}'
        | '\u{0591}'..='\u{05bd}'
        | '\u{0610}'..='\u{061a}'
        | '\u{064b}'..='\u{065f}'
        | '\u{1ab0}'..='\u{1aff}'
        | '\u{1dc0}'..='\u{1dff}'
        | '\u{20d0}'..='\u{20ff}'
        | '\u{fe20}'..='\u{fe2f}')
}

/// Whether `char` is a wide or full-width character of the common blocks.
fn is_wide(char: char) -> bool {
    matches!(char,
        '\u{1100}'..='\u{115f}'
        | '\u{2e80}'..='\u{303e}'
        | '\u{3041}'..='\u{33ff}'
        | '\u{3400}'..='\u{4dbf}'
        | '\u{4e00}'..='\u{9fff}'
        | '\u{a000}'..='\u{a4cf}'
        | '\u{ac00}'..='\u{d7a3}'
        | '\u{f900}'..='\u{faff}'
        | '\u{fe30}'..='\u{fe4f}'
        | '\u{ff00}'..='\u{ff60}'
        | '\u{ffe0}'..='\u{ffe6}'
        | '\u{1f300}'..='\u{1f64f}'
        | '\u{1f900}'..='\u{1f9ff}'
        | '\u{20000}'..='\u{2fffd}'
        | '\u{30000}'..='\u{3fffd}')
}

/// `text` cut to `width` cells, ending in an ellipsis when cut.
fn clip(text: &str, width: usize) -> String {
    if cells(text) <= width {
        return text.to_owned();
    }
    let mut kept = String::new();
    let mut used = 0;
    for char in text.chars() {
        if used + char_cells(char) + 1 > width {
            break;
        }
        used += char_cells(char);
        kept.push(char);
    }
    kept.push(ELLIPSIS);
    kept
}

fn sgr(params: &[&str]) -> String {
    format!("\x1b[{}m", params.join(";"))
}

/// The `r;g;b` parameters of a `#rrggbb` colour.
fn rgb(colour: &str) -> String {
    let channel = |at: usize| {
        colour
            .get(at..at + 2)
            .and_then(|hex| u8::from_str_radix(hex, 16).ok())
            .unwrap_or_default()
    };
    format!("{};{};{}", channel(1), channel(3), channel(5))
}

fn bg(fill: &str) -> String {
    if fill.starts_with('#') {
        format!("48;2;{}", rgb(fill))
    } else {
        fill.to_owned()
    }
}

fn fg(ink: &str) -> String {
    if ink.starts_with('#') {
        format!("38;2;{}", rgb(ink))
    } else {
        ink.to_owned()
    }
}

fn linear(channel: u8) -> f64 {
    let value = f64::from(channel) / 255.0;
    if value <= 0.040_45 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

/// White or black, whichever stands out on `background`: by the palette
/// for a 16-colour fill, by relative luminance for a 24-bit one.
fn contrast(background: &str) -> String {
    let Some(channels) = background.strip_prefix("48;2;") else {
        let white = DARK_FILLS.contains(&background);
        return if white { "97" } else { "30" }.to_owned();
    };
    let channels: Vec<u8> = channels
        .split(';')
        .map(|part| part.parse().unwrap_or_default())
        .collect();
    let [red, green, blue] = channels[..] else {
        return "30".to_owned();
    };
    let luminance = 0.2126 * linear(red) + 0.7152 * linear(green) + 0.0722 * linear(blue);
    if luminance > EVEN_CONTRAST {
        "38;2;0;0;0".to_owned()
    } else {
        "38;2;255;255;255".to_owned()
    }
}

fn ink(theme: &Theme, background: &str) -> String {
    theme.ink.map_or_else(|| contrast(background), fg)
}

/// The foreground naming the colour of `background`: `4x` becomes `3x`,
/// `10x` becomes `9x` and `48;2;…` becomes `38;2;…`.
fn as_fg(background: &str) -> String {
    background.strip_prefix("48;2;").map_or_else(
        || {
            background
                .parse::<u32>()
                .map_or_else(|_| background.to_owned(), |code| (code - 10).to_string())
        },
        |channels| format!("38;2;{channels}"),
    )
}

/// One line-1 segment as it is drawn.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Piece {
    module: Module,
    fill: String,
    text: String,
}

fn fill(segment: &Segment, theme: Option<&Theme>) -> String {
    let Some(theme) = theme else {
        return String::new();
    };
    let colour = match segment.status {
        Status::Alert => theme.alert,
        Status::Warn => theme.warn,
        Status::Stated => match segment.module {
            Module::Model => theme.model,
            Module::Project => theme.project,
            Module::ActiveTime => theme.active_time,
            Module::Cost => theme.cost,
            Module::Instance | Module::Mcp | Module::Hooks => theme.mcp,
        },
    };
    bg(colour)
}

/// Line 1: each separator in the fill it closes on the fill it opens, the
/// last one on the terminal's own background.
fn line_one(pieces: &[Piece], style: &Style) -> String {
    let Some(theme) = &style.theme else {
        return pieces
            .iter()
            .map(|piece| piece.text.as_str())
            .collect::<Vec<_>>()
            .join(PLAIN_SEPARATOR);
    };
    let separator = style.glyphs.separator();
    let mut drawn = String::new();
    for (index, piece) in pieces.iter().enumerate() {
        drawn += &sgr(&[&ink(theme, &piece.fill), &piece.fill]);
        drawn += &format!(" {} ", piece.text);
        if !separator.is_empty() {
            let following = pieces
                .get(index + 1)
                .map_or(DEFAULT_BG, |next| next.fill.as_str());
            drawn += &sgr(&[&as_fg(&piece.fill), following]);
            drawn += separator;
        }
    }
    drawn + RESET
}

/// `piece` with the short cost label when it is the cost segment.
fn narrow(piece: Piece) -> Piece {
    let long = format!(" {COST_LABEL}");
    match piece.text.strip_suffix(&long) {
        Some(amount) if piece.module == Module::Cost => Piece {
            text: format!("{amount} {COST_LABEL_NARROW}"),
            ..piece
        },
        _ => piece,
    }
}

/// The pieces that fit `width`: narrow the cost, drop by [`DROP_ORDER`],
/// clip the first.
fn fit_line_one(pieces: Vec<Piece>, style: &Style, width: usize) -> Vec<Piece> {
    let mut kept = pieces;
    if cells(&line_one(&kept, style)) > width {
        kept = kept.into_iter().map(narrow).collect();
    }
    for module in DROP_ORDER {
        if cells(&line_one(&kept, style)) <= width {
            return kept;
        }
        kept.retain(|piece| piece.module != module);
    }
    while !kept.is_empty() {
        let excess = cells(&line_one(&kept, style)).saturating_sub(width);
        if excess == 0 {
            break;
        }
        let head = cells(&kept[0].text);
        if head >= excess + 2 {
            kept[0].text = clip(&kept[0].text, head - excess);
        } else {
            kept.remove(0);
        }
    }
    kept
}

/// The colour a bar fills with: by pace for a limit window, else by used
/// share.
fn bar_fill<'a>(bar: &Bar, theme: &'a Theme) -> &'a str {
    let Some(pace) = bar.pace else {
        return if bar.ratio < CALM_BELOW {
            theme.calm
        } else if bar.ratio < CAUTION_BELOW {
            theme.caution
        } else {
            theme.danger
        };
    };
    if bar.ratio >= LIMIT_DANGER_FROM || pace >= FAR_OVER {
        theme.danger
    } else if pace > ON_PACE {
        theme.caution
    } else if pace < -ON_PACE {
        theme.under
    } else {
        theme.calm
    }
}

/// `bar` drawn `width` cells wide in eighth-cell units, with its pace
/// marker.
fn draw_bar(bar: &Bar, width: usize, style: &Style) -> String {
    let units = usize::try_from(whole(bar.ratio * to_f64(width as u64) * 8.0 + 0.5)).unwrap_or(0);
    let (full, eighths) = (units / 8, units % 8);
    let partial = (eighths > 0 && style.glyphs != Glyphs::Ascii).then(|| BAR_PARTIAL[eighths - 1]);
    let rest = width - full - usize::from(partial.is_some());
    let marker = bar.expected.map(|expected| {
        let at = usize::try_from(whole(expected * to_f64(width as u64) / 100.0)).unwrap_or(0);
        at.min(width - 1)
    });
    let Some(theme) = &style.theme else {
        let mut glyphs = vec![style.glyphs.full(); full];
        glyphs.extend(partial);
        glyphs.extend(std::iter::repeat_n(style.glyphs.track(), rest));
        if let Some(at) = marker {
            glyphs[at] = style.glyphs.marker();
        }
        return glyphs.concat();
    };
    let fill = bg(bar_fill(bar, theme));
    let track = bg(theme.track);
    let mut runs = vec![(fill.clone(), " "); full];
    runs.extend(partial.map(|glyph| (format!("{};{track}", as_fg(&fill)), glyph)));
    runs.extend(std::iter::repeat_n((track.clone(), " "), rest));
    if let Some(at) = marker {
        let own = if at < full { &fill } else { &track };
        runs[at] = (format!("{};{own}", contrast(own)), style.glyphs.marker());
    }
    let mut drawn = String::new();
    let mut previous: Option<&str> = None;
    for (params, glyph) in &runs {
        if previous != Some(params.as_str()) {
            drawn += &sgr(&[params]);
            previous = Some(params);
        }
        drawn += glyph;
    }
    drawn + RESET
}

/// Meter-row text with `params` on the terminal's own background.
fn text(text: &str, style: &Style, params: &[&str]) -> String {
    if style.theme.is_none() {
        return text.to_owned();
    }
    let mut all = params.to_vec();
    all.push(DEFAULT_BG);
    format!("{}{text}{RESET}", sgr(&all))
}

/// The pace column's text and parameters; `None` when blank.
fn pace_column(bar: &Bar) -> Option<(String, &'static [&'static str])> {
    if let Some(pace) = bar.pace {
        return Some(if pace > ON_PACE {
            let colour: &'static [&'static str] = if pace >= FAR_OVER {
                &[FAR_OVER_FG]
            } else {
                &[OVER_FG]
            };
            (format!("+{pace}%"), colour)
        } else if pace < -ON_PACE {
            (format!("{pace}%"), &[UNDER_FG])
        } else {
            ("~".to_owned(), &[DIM, DEFAULT_FG])
        });
    }
    bar.cache_share
        .map(|share| (format!("{share}%c"), &[DIM, DEFAULT_FG][..]))
}

/// The grid form of one render.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Grid {
    bar_cells: usize,
    pace: bool,
    detail: bool,
}

/// One meter row: label, bar, percent, pace or cache, detail. A blank
/// inner field keeps its cells; a blank trailing field is not drawn.
fn meter_row(bar: &Bar, style: &Style, grid: Grid) -> String {
    let mut fields = vec![
        text(
            &format!("{:<LABEL_CELLS$}", bar.label),
            style,
            &[BOLD, DEFAULT_FG],
        ),
        draw_bar(bar, grid.bar_cells, style),
        text(
            &format!("{:>3}%", bar.percent()),
            style,
            &[BOLD, DEFAULT_FG],
        ),
    ];
    let detail = bar.detail.as_deref().filter(|_| grid.detail);
    match pace_column(bar).filter(|_| grid.pace) {
        Some((pace, params)) => fields.push(text(&format!("{pace:>PACE_CELLS$}"), style, params)),
        None if grid.pace && detail.is_some() => fields.push(" ".repeat(PACE_CELLS)),
        None => {}
    }
    if let Some(detail) = detail {
        fields.push(text(detail, style, &[DIM, DEFAULT_FG]));
    }
    fields.join(" ")
}

/// The bar cells and whether pace and detail print; `None` for no row.
fn meter_grid(bars: &[Bar], width: Option<usize>) -> Option<Grid> {
    let Some(width) = width else {
        return Some(Grid {
            bar_cells: BAR_WIDTH,
            pace: true,
            detail: true,
        });
    };
    let widest = bars
        .iter()
        .filter_map(|bar| bar.detail.as_deref())
        .map(cells)
        .max()
        .unwrap_or(0);
    let forms = [
        ((width + 1).checked_sub(GRID_CELLS + widest + 1), true, true),
        ((width + 1).checked_sub(GRID_CELLS), true, false),
        (
            width.checked_sub(LABEL_CELLS + PERCENT_CELLS + 2),
            false,
            false,
        ),
    ];
    forms.into_iter().find_map(|(room, pace, detail)| {
        let bar_cells = BAR_WIDTH.min(room?);
        (bar_cells >= MIN_BAR).then_some(Grid {
            bar_cells,
            pace,
            detail,
        })
    })
}

/// The rows of line 1 from `segments` and one meter row per bar, in
/// `style`, fitted to `width` cells when it is known.
pub fn render(
    segments: &[Segment],
    bars: &[Bar],
    style: &Style,
    width: Option<usize>,
) -> Vec<String> {
    let mut pieces: Vec<Piece> = segments
        .iter()
        .map(|segment| Piece {
            module: segment.module,
            fill: fill(segment, style.theme.as_ref()),
            text: segment.text.clone(),
        })
        .collect();
    if let Some(width) = width {
        pieces = fit_line_one(pieces, style, width);
    }
    let mut rows = Vec::new();
    if !pieces.is_empty() {
        rows.push(line_one(&pieces, style));
    }
    if let Some(grid) = meter_grid(bars, width).filter(|_| !bars.is_empty()) {
        if !rows.is_empty() {
            rows.push(if style.theme.is_none() { "" } else { RESET }.to_owned());
        }
        rows.extend(bars.iter().map(|bar| meter_row(bar, style, grid)));
    }
    if style.glyphs == Glyphs::Ascii {
        rows = rows.iter().map(|row| ascii_only(row)).collect();
    }
    rows
}

/// `row` in ASCII alone: fixed spellings, accented Latin letters without
/// their marks, `?` for any other character.
fn ascii_only(row: &str) -> String {
    let row = row
        .replace(" \u{b7} ", " ")
        .replace('\u{b7}', "-")
        .replace(ELLIPSIS, "~");
    row.chars().filter_map(ascii_char).collect()
}

fn ascii_char(char: char) -> Option<char> {
    if char.is_ascii() {
        return Some(char);
    }
    if is_combining(char) {
        return None;
    }
    // The base letters of U+00C0 to U+00FF; `?` where there is none.
    const LATIN1: &str = "AAAAAA?CEEEEIIII?NOOOOO??UUUUY??aaaaaa?ceeeeiiii?nooooo??uuuuy?y";
    let code = u32::from(char);
    Some(
        code.checked_sub(0xc0)
            .and_then(|at| LATIN1.chars().nth(usize::try_from(at).ok()?))
            .unwrap_or('?'),
    )
}

/// The text the host prints: the rows, each ended by a line break, or the
/// model name alone (`eawf` without one) when line 1 is empty, since the
/// host shows an empty output as a blank status line.
pub fn render_text(payload: &Map<String, Value>, rows: &[String]) -> String {
    if rows.first().is_none_or(|row| row.trim().is_empty()) {
        return format!("{}\n", model_label(payload).unwrap_or("eawf"));
    }
    rows.join("\n") + "\n"
}

// ----------------------------------------------------------------- entry

/// Renders the status line for the payload on standard input and writes
/// it on standard output; always exits 0.
pub fn main() -> ExitCode {
    let mut bytes = Vec::new();
    // An unreadable payload renders as an empty one.
    let _ = io::stdin().lock().read_to_end(&mut bytes);
    let payload = match serde_json::from_slice(&bytes) {
        Ok(Value::Object(payload)) => payload,
        _ => Map::new(),
    };
    let var = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    let style = Style::from_vars(var);
    let project_dir = payload_dir(&payload);
    let width =
        var("COLUMNS").and_then(|columns| fit_width(&columns, padding(project_dir.as_deref())));
    let now = now_seconds();
    let context = repo_context(project_dir.as_deref(), now);
    let segments = segments(&payload, &context);
    let bars = bars(&payload, now);
    let text = render_text(&payload, &render(&segments, &bars, &style, width));
    catalogue::emit_status_line(&text);
    ExitCode::SUCCESS
}

/// The current time in Unix seconds.
fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |since| since.as_secs_f64())
}

/// The folder the payload works in: `cwd`, else `workspace.current_dir`,
/// else `workspace.project_dir`, the first that is a folder; else the
/// process directory.
fn payload_dir(payload: &Map<String, Value>) -> Option<PathBuf> {
    let process_dir = std::env::current_dir().ok()?;
    let workspace = payload.get("workspace");
    [
        payload.get("cwd"),
        workspace.and_then(|block| block.get("current_dir")),
        workspace.and_then(|block| block.get("project_dir")),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_str)
    .map(|dir| process_dir.join(dir))
    .find(|dir| dir.is_dir())
    .or(Some(process_dir))
}

/// The fit width: `COLUMNS` less the host indent and `padding`; `None`
/// when `COLUMNS` is not a positive whole number.
fn fit_width(columns: &str, padding: usize) -> Option<usize> {
    let columns: usize = columns.trim().parse().ok().filter(|columns| *columns > 0)?;
    Some(columns.saturating_sub(HOST_INDENT + padding))
}

/// `statusLine.padding` of the first Claude Code settings file that holds
/// a `statusLine`: the checkout's local, then its project, then the
/// user's file; 0 without one.
fn padding(project_dir: Option<&Path>) -> usize {
    let mut files = Vec::new();
    if let Some(dir) = project_dir {
        let claude = dir.join(".claude");
        files.push(claude.join("settings.local.json"));
        files.push(claude.join("settings.json"));
    }
    if let Ok(user) = User::host() {
        files.push(user.home.join(".claude").join("settings.json"));
    }
    files
        .iter()
        .filter_map(|file| {
            let settings: Value = serde_json::from_slice(&fs::read(file).ok()?).ok()?;
            settings.get("statusLine").cloned()
        })
        .next()
        .and_then(|line| line.get("padding")?.as_u64())
        .map_or(0, |padding| usize::try_from(padding).unwrap_or(usize::MAX))
}

/// The instance and hook failures of the managed repository `dir` lies
/// in; empty outside one.
fn repo_context(dir: Option<&Path>, now: f64) -> Context {
    let Some(repo) = dir
        .and_then(|dir| Repo::discover(dir, &Env::from_process()).ok())
        .filter(|repo| repo.class == Class::Managed)
    else {
        return Context::default();
    };
    let instance = probe::target(None)
        .ok()
        .map(|target| target.instance.as_str().to_owned())
        .filter(|name| name != "default");
    Context {
        instance,
        hooks_failed: hooks_failed(&repo, now),
    }
}

/// The hook failures of `repo` the hooks segment counts.
fn hooks_failed(repo: &Repo, now: f64) -> u32 {
    let Ok(hooks) = repo.runtime(RuntimeKind::Hooks) else {
        return 0;
    };
    let log = fs::read_to_string(hooks.join(health::HEALTH_FILE)).unwrap_or_default();
    let ack = fs::read_to_string(hooks.join(ACK_FILE)).ok();
    count_failures(&log, ack.as_deref(), now)
}

/// Counts the rows of `log` whose `at` is after both the
/// `acknowledged_at` of `ack` and 24 hours before `now`, read backward
/// from the end, stopping at an older row or at [`HOOKS_MAX`]. Hub rows
/// and guard denials are no hook failures and are left out. An
/// unreadable acknowledgement counts as none, so it never hides failures;
/// an unreadable row is skipped.
fn count_failures(log: &str, ack: Option<&str>, now: f64) -> u32 {
    let acknowledged = ack
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .and_then(|ack| iso_seconds(ack.get("acknowledged_at")?.as_str()?));
    let since = acknowledged.map_or(now - HOOKS_WINDOW, |at| at.max(now - HOOKS_WINDOW));
    let mut count = 0;
    for row in log
        .lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
    {
        let Some(at) = row.get("at").and_then(Value::as_str).and_then(iso_seconds) else {
            continue;
        };
        if at <= since {
            break;
        }
        if row.get("hook").and_then(Value::as_str) == Some(HUB_HOOK)
            || row.get("code").and_then(Value::as_str)
                == Some(health::Code::DenialUnrecorded.as_str())
        {
            continue;
        }
        count += 1;
        if count == HOOKS_MAX {
            break;
        }
    }
    count
}

/// Acknowledges the hook failures of the managed repository of the
/// process directory: writes `ack.json` and prints the count it cleared
/// on standard output. Exits 1 without writing outside a managed
/// repository or when the file cannot be written.
pub fn ack_main() -> ExitCode {
    let repo = std::env::current_dir()
        .ok()
        .and_then(|dir| Repo::discover(&dir, &Env::from_process()).ok())
        .filter(|repo| repo.class == Class::Managed);
    let Some(repo) = repo else {
        return ExitCode::FAILURE;
    };
    match acknowledge(&repo) {
        Ok(count) => {
            catalogue::emit_count(count);
            ExitCode::SUCCESS
        }
        Err(_) => ExitCode::FAILURE,
    }
}

/// Writes `ack.json` with the current time through a temporary file and a
/// rename, and returns the failures it cleared.
///
/// # Errors
///
/// Returns the operating system error of a hooks folder or file that
/// cannot be created, written or renamed.
fn acknowledge(repo: &Repo) -> io::Result<u32> {
    let hooks = repo.runtime(RuntimeKind::Hooks)?;
    let count = hooks_failed(repo, now_seconds());
    let mut text = json!({ "acknowledged_at": health::now_rfc3339() }).to_string();
    text.push('\n');
    let path = hooks.join(ACK_FILE);
    let temporary = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let written = private_file_options()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&temporary)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .and_then(|()| fs::rename(&temporary, &path));
    if written.is_err() {
        // Best effort: the write's own error is the one to report.
        let _ = fs::remove_file(&temporary);
    }
    written.map(|()| count)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};

    use serde_json::{Map, Value, json};

    use super::{
        Bar, Context, Glyphs, Module, Segment, Status, Style, ascii_only, bars, cells, clip,
        count_failures, countdown, fit_width, hooks_segment, iso_seconds, pace_column, render,
        render_text, reset_seconds, round_half_up, segments, tokens,
    };

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    /// One golden case of `tests/fixtures/statusline/`.
    struct Case {
        name: String,
        payload: Map<String, Value>,
        env: BTreeMap<String, String>,
        now: f64,
        expected: String,
        /// The rows without the MCP segment, which no source of this
        /// release states: `entry.out` where it differs, else the golden.
        entry: String,
    }

    fn cases() -> Result<Vec<Case>, Box<dyn std::error::Error>> {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/statusline");
        let mut dirs: Vec<PathBuf> = fs::read_dir(&root)?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<Result<_, _>>()?;
        dirs.sort();
        dirs.iter()
            .map(|dir| {
                let case: Value = serde_json::from_slice(&fs::read(dir.join("case.json"))?)?;
                let Value::Object(payload) =
                    serde_json::from_slice(&fs::read(dir.join("stdin.json"))?)?
                else {
                    return Err("stdin.json is no object".into());
                };
                let env = fs::read_to_string(dir.join("env"))?
                    .lines()
                    .filter_map(|line| line.split_once('='))
                    .map(|(key, value)| (key.to_owned(), value.to_owned()))
                    .collect();
                let expected = fs::read_to_string(dir.join("expected.out"))?;
                let entry =
                    fs::read_to_string(dir.join("entry.out")).unwrap_or_else(|_| expected.clone());
                Ok(Case {
                    name: dir.file_name().unwrap_or_default().to_string_lossy().into(),
                    payload,
                    env,
                    now: case["now_unix"].as_f64().ok_or("no now_unix")?,
                    expected,
                    entry,
                })
            })
            .collect()
    }

    /// Renders `case` with the hooks count of the goldens and, when
    /// `mcp`, the MCP segment the 0.7.2 test injected after the cost.
    fn render_case(case: &Case, mcp: bool) -> String {
        let var = |name: &str| {
            case.env
                .get(name)
                .cloned()
                .filter(|value| !value.is_empty())
        };
        let style = Style::from_vars(var);
        let width = var("COLUMNS").and_then(|columns| fit_width(&columns, 0));
        let context = Context {
            instance: None,
            hooks_failed: 12,
        };
        let mut line = segments(&case.payload, &context);
        if mcp {
            let after_cost = line
                .iter()
                .position(|segment| segment.module == Module::Cost)
                .map_or(line.len(), |at| at + 1);
            line.insert(
                after_cost,
                Segment {
                    module: Module::Mcp,
                    text: "MCP: 3/6".to_owned(),
                    status: Status::Warn,
                },
            );
        }
        let rows = render(&line, &bars(&case.payload, case.now), &style, width);
        render_text(&case.payload, &rows)
    }

    #[test]
    fn statusline_goldens_render_function_matches_every_0_7_2_golden() -> TestResult {
        let cases = cases()?;
        assert_eq!(cases.len(), 10);
        for case in &cases {
            assert_eq!(render_case(case, true), case.expected, "{}", case.name);
        }
        Ok(())
    }

    #[test]
    fn statusline_goldens_without_mcp_match_the_entry_point_bytes() -> TestResult {
        for case in &cases()? {
            let text = render_case(case, false);
            assert_eq!(text, case.entry, "{}", case.name);
            assert!(!text.contains("MCP"), "{}", case.name);
            if case.env.contains_key("NO_COLOR") {
                assert!(!text.contains('\x1b'), "{}", case.name);
            }
        }
        Ok(())
    }

    #[test]
    fn fit_width_takes_the_indent_and_padding_off_columns() {
        assert_eq!(fit_width("122", 0), Some(120));
        assert_eq!(fit_width(" 124 ", 2), Some(120));
        assert_eq!(fit_width("2", 0), Some(0));
        assert_eq!(fit_width("1", 5), Some(0));
        for columns in ["0", "", "-3", "12x", "4.5"] {
            assert_eq!(fit_width(columns, 0), None, "{columns:?}");
        }
    }

    #[test]
    fn style_follows_no_color_then_the_variables() {
        let style = |pairs: &[(&str, &str)]| {
            let env: BTreeMap<&str, &str> = pairs.iter().copied().collect();
            Style::from_vars(|name| env.get(name).map(|value| (*value).to_owned()))
        };
        let plain = style(&[("NO_COLOR", "1"), ("EAWF_STATUSLINE_THEME", "ansi")]);
        assert_eq!(plain.theme, None);
        assert_eq!(plain.glyphs, Glyphs::Nerd);
        assert_eq!(style(&[("EAWF_STATUSLINE_THEME", "none")]).theme, None);
        assert_eq!(
            style(&[("EAWF_STATUSLINE_THEME", "dark")]).theme,
            style(&[("EAWF_STATUSLINE_THEME", "catppuccin-mocha")]).theme
        );
        assert_eq!(
            style(&[("EAWF_STATUSLINE_THEME", "bogus")]).theme,
            style(&[]).theme
        );
        assert_eq!(
            style(&[("EAWF_STATUSLINE_GLYPHS", "unicode")]).glyphs,
            Glyphs::Unicode
        );
        assert_eq!(
            style(&[("TERM", "linux"), ("EAWF_STATUSLINE_GLYPHS", "nerd")]).glyphs,
            Glyphs::Ascii
        );
        assert_eq!(
            style(&[("LANG", "C"), ("EAWF_STATUSLINE_GLYPHS", "nerd")]).glyphs,
            Glyphs::Ascii
        );
        assert_eq!(
            style(&[("LC_ALL", "en_US.UTF-8"), ("LANG", "C")]).glyphs,
            Glyphs::Nerd
        );
    }

    #[test]
    fn hooks_segment_warns_below_ten_and_caps_at_one_hundred() {
        let shown = |count| {
            let segment = hooks_segment(count);
            (segment.text, segment.status)
        };
        assert_eq!(shown(1), ("hooks!1".to_owned(), Status::Warn));
        assert_eq!(shown(9), ("hooks!9".to_owned(), Status::Warn));
        assert_eq!(shown(10), ("hooks!10".to_owned(), Status::Alert));
        assert_eq!(shown(99), ("hooks!99".to_owned(), Status::Alert));
        assert_eq!(shown(100), ("hooks!99+".to_owned(), Status::Alert));
        let none = segments(&Map::new(), &Context::default());
        assert!(none.is_empty());
    }

    fn row(at: &str, hook: &str) -> String {
        json!({ "at": at, "hook": hook, "code": "event_unknown" }).to_string()
    }

    #[test]
    fn count_failures_honours_the_window_the_ack_and_hub_rows() {
        let now = iso_seconds("2026-11-06T12:00:00Z").unwrap_or_default();
        let log = [
            row("2026-11-05T11:00:00.000Z", "event"),
            row("2026-11-05T13:00:00.000Z", "event"),
            row("2026-11-06T10:00:00.000Z", "hub"),
            row("2026-11-06T11:00:00.000Z", "probe"),
            "not json".to_owned(),
            row("2026-11-06T11:30:00.000Z", "legacy"),
        ]
        .join("\n");
        assert_eq!(count_failures(&log, None, now), 3);
        let ack = r#"{"acknowledged_at": "2026-11-06T11:00:00.000Z"}"#;
        assert_eq!(count_failures(&log, Some(ack), now), 1);
        assert_eq!(count_failures(&log, Some("{garbage"), now), 3);
        let old = r#"{"acknowledged_at": "2026-01-01T00:00:00Z"}"#;
        assert_eq!(count_failures(&log, Some(old), now), 3);
        assert_eq!(count_failures("", None, now), 0);
    }

    #[test]
    fn count_failures_leaves_out_guard_denials() {
        let now = iso_seconds("2026-11-06T12:00:00Z").unwrap_or_default();
        let denial = json!({
            "at": "2026-11-06T11:00:00.000Z",
            "hook": "guard",
            "code": "denial_unrecorded",
        })
        .to_string();
        let log = [
            row("2026-11-06T10:00:00.000Z", "probe"),
            denial.clone(),
            denial.clone(),
            row("2026-11-06T11:30:00.000Z", "event"),
            denial,
        ]
        .join("\n");
        assert_eq!(count_failures(&log, None, now), 2);
        let denials = vec![
            json!({ "at": "2026-11-06T11:00:00.000Z", "code": "denial_unrecorded" })
                .to_string();
            150
        ]
        .join("\n");
        assert_eq!(count_failures(&denials, None, now), 0);
    }

    #[test]
    fn count_failures_stops_at_one_hundred_rows() {
        let now = iso_seconds("2026-11-06T12:00:00Z").unwrap_or_default();
        let rows = |n: usize| vec![row("2026-11-06T11:00:00.000Z", "event"); n].join("\n");
        assert_eq!(count_failures(&rows(99), None, now), 99);
        assert_eq!(count_failures(&rows(100), None, now), 100);
        assert_eq!(count_failures(&rows(250), None, now), 100);
    }

    #[test]
    fn iso_seconds_reads_dates_times_fractions_and_offsets() {
        let unix = |text| iso_seconds(text);
        assert_eq!(unix("1970-01-01"), Some(0.0));
        assert_eq!(unix("2026-11-06T12:00:00+00:00"), Some(1_793_966_400.0));
        assert_eq!(unix("2026-11-06 12:00:00Z"), Some(1_793_966_400.0));
        assert_eq!(unix("2026-11-06T12:00"), Some(1_793_966_400.0));
        assert_eq!(unix("2026-11-06T14:00:00+02:00"), Some(1_793_966_400.0));
        assert_eq!(unix("2026-11-06T11:00:00-0100"), Some(1_793_966_400.0));
        assert_eq!(unix("2000-02-29T00:00:00.5Z"), Some(951_782_400.5));
        for bad in [
            "soon",
            "",
            "2026-13-01",
            "2026-02-30",
            "2026-11-06T24:00",
            "2026-11-06T12:00:00+2",
            "2026-11-06T12:00:00.",
            "2026-11-06T12:00:00+\u{e9}\u{e9}",
        ] {
            assert_eq!(unix(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn reset_seconds_reads_seconds_milliseconds_and_iso() {
        assert_eq!(reset_seconds(&json!(1_793_966_400)), Some(1_793_966_400.0));
        assert_eq!(
            reset_seconds(&json!(1_793_966_400_000_u64)),
            Some(1_793_966_400.0)
        );
        assert_eq!(
            reset_seconds(&json!("2026-11-06T12:00:00Z")),
            Some(1_793_966_400.0)
        );
        assert_eq!(reset_seconds(&json!(null)), None);
        assert_eq!(reset_seconds(&json!(true)), None);
        assert_eq!(reset_seconds(&json!(-1e12)), None);
    }

    fn limit(used: f64, reset_in: f64) -> Bar {
        let payload = json!({ "rate_limits": { "five_hour": {
            "used_percentage": used, "resets_at": 1_000_000.0 + reset_in } } });
        let Value::Object(payload) = payload else {
            return bars(&Map::new(), 0.0).remove(0);
        };
        bars(&payload, 1_000_000.0).remove(0)
    }

    #[test]
    fn pace_prints_sign_beyond_three_points_and_settles_early() {
        let column = |bar: &Bar| pace_column(bar).map(|(text, _)| text);
        // 18000 s window; resets in 9000 s: expected 50 %.
        assert_eq!(column(&limit(46.0, 9000.0)).as_deref(), Some("-4%"));
        assert_eq!(column(&limit(47.0, 9000.0)).as_deref(), Some("~"));
        assert_eq!(column(&limit(53.0, 9000.0)).as_deref(), Some("~"));
        assert_eq!(column(&limit(54.0, 9000.0)).as_deref(), Some("+4%"));
        assert_eq!(column(&limit(60.0, 9000.0)).as_deref(), Some("+10%"));
        assert_eq!(column(&limit(61.0, 9000.0)).as_deref(), Some("+11%"));
        assert_eq!(limit(53.5, 9000.0).pace, Some(4));
        assert_eq!(limit(46.5, 9000.0).pace, Some(-4));
        // The first 2 % of the window, a passed reset and one beyond L.
        assert_eq!(limit(30.0, 17_800.0).pace, Some(0));
        assert_eq!(limit(30.0, -5.0).pace, Some(0));
        assert_eq!(limit(30.0, -5.0).detail.as_deref(), Some("0m"));
        assert_eq!(limit(30.0, 20_000.0).pace, Some(0));
    }

    #[test]
    fn counts_and_durations_format_as_the_goldens_do() {
        assert_eq!(countdown(7530.0), "2h05m");
        assert_eq!(countdown(187_800.0), "2d4h");
        assert_eq!(countdown(59.9), "0m");
        assert_eq!(countdown(2520.0), "42m");
        assert_eq!(tokens(950), "950");
        assert_eq!(tokens(68_000), "68K");
        assert_eq!(tokens(999_499), "999K");
        assert_eq!(tokens(999_500), "1.0M");
        assert_eq!(tokens(1_000_000), "1.0M");
        assert_eq!(round_half_up(2.5), 3);
        assert_eq!(round_half_up(-2.5), -3);
        assert_eq!(round_half_up(-27.166), -27);
    }

    #[test]
    fn session_share_starts_at_one_minute_and_cache_share_spans_zero_to_all() {
        let line = |cost: Value| {
            let Value::Object(payload) = json!({ "cost": cost }) else {
                return Vec::new();
            };
            segments(&payload, &Context::default())
                .into_iter()
                .map(|segment| segment.text)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            line(json!({"total_duration_ms": 59_999, "total_api_duration_ms": 30_000})),
            ["0m"]
        );
        assert_eq!(
            line(json!({"total_duration_ms": 60_000, "total_api_duration_ms": 30_000})),
            ["1m \u{b7} 50% active"]
        );
        assert_eq!(
            line(json!({"total_duration_ms": 60_000, "api_duration_ms": 90_000})),
            ["1m \u{b7} 100% active"]
        );
        assert!(line(json!({"total_duration_ms": 0})).is_empty());
        let share = |read: u64, fresh: u64| {
            let payload = json!({ "context_window": { "context_window_size": 1000,
                "current_usage": { "input_tokens": fresh, "cache_creation_input_tokens": 0,
                    "cache_read_input_tokens": read } } });
            let Value::Object(payload) = payload else {
                return None;
            };
            bars(&payload, 0.0).first().and_then(|bar| bar.cache_share)
        };
        assert_eq!(share(0, 10), Some(0));
        assert_eq!(share(10, 0), Some(100));
        assert_eq!(share(0, 0), None);
    }

    #[test]
    fn the_instance_segment_follows_the_model_and_drops_before_the_cost() {
        let Value::Object(payload) = json!({ "model": "Opus", "cost": { "total_cost_usd": 1 } })
        else {
            return;
        };
        let context = Context {
            instance: Some("dev".to_owned()),
            hooks_failed: 0,
        };
        let style = Style {
            theme: None,
            glyphs: Glyphs::Nerd,
        };
        let line = segments(&payload, &context);
        let whole = render(&line, &[], &style, None);
        assert_eq!(whole, ["Opus | dev | $1.00 API-equivalent"]);
        let narrow = render(&line, &[], &style, Some(24));
        assert_eq!(narrow, ["Opus | $1.00 API-eq"]);
    }

    #[test]
    fn an_empty_line_one_prints_the_model_or_eawf() {
        let Value::Object(payload) = json!({ "model": { "id": "m-1" } }) else {
            return;
        };
        assert_eq!(render_text(&payload, &[]), "m-1\n");
        assert_eq!(render_text(&Map::new(), &[String::new()]), "eawf\n");
        assert_eq!(render_text(&Map::new(), &["a".to_owned()]), "a\n");
    }

    #[test]
    fn cells_skip_escapes_and_count_wide_and_combining_characters() {
        assert_eq!(cells("\x1b[97;45m ab \x1b[0m"), 4);
        assert_eq!(cells("\u{4e2d}e\u{301}"), 3);
        assert_eq!(clip("abcdef", 4), "abc\u{2026}");
        assert_eq!(clip("abc", 3), "abc");
        assert_eq!(
            ascii_only("1m \u{b7} 5% \u{e9}\u{c6}\u{2026}\u{4e2d}"),
            "1m 5% e?~?"
        );
    }
}
