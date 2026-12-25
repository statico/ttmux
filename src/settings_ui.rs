//! The in-app settings editor: a two-column panel that mutates a live `Config`.
//!
//! The whole point of ttmux is that you never have to read a config-file man
//! page, so every knob in [`Config`] is reachable here. [`fields`] lists a
//! section's rows and [`set`] writes one back, matched only by row index:
//! insert a row in one and the other silently edits the wrong field, which is
//! what `every_field_round_trips_through_the_setter` and
//! `every_config_key_has_a_row` exist to catch.

use crossterm::event::{KeyCode, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier, Style};

use crate::action::{Action, ALL_ACTIONS};
use crate::color_picker::{self, Picker};
use crate::config::{
    BarEffect, Binding, BorderStyle, BusySpinner, Chord, Config, KeysPreset, Placement, Rgb,
    TabNumberKeys, TitlePosition,
};
use crate::layout::Rect;
use crate::line_edit::LineEdit;
use crate::open;

/// What the app should do once the overlay has handled an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Continue,
    Close,
    /// The config changed; re-apply it to the running session.
    Apply,
    /// Save again, for when saving the change itself failed.
    Save,
}

pub const SECTIONS: &[&str] = &[
    "General",
    "Appearance",
    "Status bar",
    "Agents",
    "Open",
    "Keys",
    "About",
];

/// Index of the open section: placement, then a `pattern → command` row
/// per file type, then a row that adds one.
const OPEN: usize = 4;
/// Index of the (dynamic) key-bindings section.
const KEYS: usize = 5;
/// Index of the read-only About section. It has no fields, so nothing in it
/// can be selected or edited; `draw` paints it as text.
const ABOUT: usize = 6;

const BORDER_STYLES: &[&str] = &[
    "curved", "square", "heavy", "double", "dashed", "divider", "none",
];
const TITLE_POSITIONS: &[&str] = &["top", "bottom", "hidden"];
const EFFECTS: &[&str] = &["flat", "starfield", "gradient"];
const SPINNERS: &[&str] = &["none", "braille", "circle", "line", "dots"];
const KEYS_PRESETS: &[&str] = &["vim", "tmux", "screen"];
const TAB_NUMBER_KEYS: &[&str] = &["ctrl", "alt", "ctrl-shift", "off"];
const PLACEMENTS: &[&str] = &["smart", "right", "left", "down", "up", "float"];

/// Programs that show a file in a pane and stay open, and the extension
/// each one is for (empty for any). Only those on `$PATH` are offered.
const VIEWERS: &[(&str, &str, &str)] = &[
    ("glow", "glow -p -w \"$(tput cols)\" {}", ".md"),
    ("mdcat", "mdcat -p {}", ".md"),
    ("jq", "jq -C . {} | less -R", ".json"),
    ("csvlens", "csvlens {}", ".csv"),
    ("vd", "vd {}", ".csv"),
    ("bat", "bat --paging=always {}", ""),
    ("less", open::FALLBACK, ""),
    ("vim", "vim -R {}", ""),
    ("nvim", "nvim -R {}", ""),
    ("hx", "hx {}", ""),
    ("micro", "micro {}", ""),
    ("nano", "nano -v {}", ""),
    ("emacs", "emacs -nw {}", ""),
];

fn on_path(program: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(program).is_file()))
}

/// The commands to offer for `key`: programs for those extensions first,
/// then the ones for any file. `current` stays at the top.
fn viewers_for(key: &str, current: Option<&str>) -> Vec<String> {
    let specific = |ext: &str| !ext.is_empty() && open::fit(key, &format!("x{ext}")).is_some();
    let mut out: Vec<String> = current.map(str::to_string).into_iter().collect();
    for pass in [true, false] {
        for (prog, cmd, sample) in VIEWERS {
            let fits = if pass {
                specific(sample)
            } else {
                sample.is_empty()
            };
            if fits && (*prog == "less" || on_path(prog)) && !out.iter().any(|c| c == cmd) {
                out.push(cmd.to_string());
            }
        }
    }
    out
}

/// The rows of the open picker as (shown, value). Typed text that is not
/// one of them is a row too, so anything can be written by hand.
fn open_choices(pattern: Option<&str>, cmds: &[String], filter: &str) -> Vec<(String, String)> {
    let f = filter.trim().to_ascii_lowercase();
    let hit = |s: &str| f.is_empty() || s.to_ascii_lowercase().contains(&f);
    let mut out: Vec<(String, String)> = match pattern {
        None => vec![],
        Some(_) => cmds
            .iter()
            .filter(|c| hit(c))
            .map(|c| (c.clone(), c.clone()))
            .collect(),
    };
    if !f.is_empty() {
        let own = match pattern {
            None => open::extensions(filter),
            Some(_) => filter.trim().to_string(),
        };
        // Last, under the matches, so typing part of a name still picks it.
        if !own.is_empty() && !out.iter().any(|(_, v)| *v == own) {
            out.push((format!("use: {own}"), own));
        }
    }
    out
}

/// How a field is edited.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    Bool,
    Int { min: i64, max: i64 },
    Text,
    Colour,
    Choice(&'static [&'static str]),
    List,
}

/// One editable row. `label` is empty for key bindings, whose left-hand side
/// is the binding itself and whose value reads `binding → action`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Field {
    label: &'static str,
    kind: Kind,
    value: String,
}

// ------------------------------------------------------------- field table

fn bool_f(label: &'static str, v: bool) -> Field {
    Field {
        label,
        kind: Kind::Bool,
        value: v.to_string(),
    }
}
fn int_f(label: &'static str, v: u64, min: i64, max: i64) -> Field {
    Field {
        label,
        kind: Kind::Int { min, max },
        value: v.to_string(),
    }
}
fn text_f(label: &'static str, v: &str) -> Field {
    Field {
        label,
        kind: Kind::Text,
        value: v.to_string(),
    }
}
fn colour_f(label: &'static str, v: Rgb) -> Field {
    Field {
        label,
        kind: Kind::Colour,
        value: v.to_string(),
    }
}
fn list_f(label: &'static str, v: &[String]) -> Field {
    Field {
        label,
        kind: Kind::List,
        value: v.join(", "),
    }
}
fn choice_f(label: &'static str, opts: &'static [&'static str], v: &str) -> Field {
    Field {
        label,
        kind: Kind::Choice(opts),
        value: v.to_string(),
    }
}

fn border_style_name(s: BorderStyle) -> &'static str {
    match s {
        BorderStyle::Curved => "curved",
        BorderStyle::Square => "square",
        BorderStyle::Heavy => "heavy",
        BorderStyle::Double => "double",
        BorderStyle::Dashed => "dashed",
        BorderStyle::Divider => "divider",
        BorderStyle::None => "none",
    }
}

fn effect_name(e: BarEffect) -> &'static str {
    match e {
        BarEffect::Flat => "flat",
        BarEffect::Starfield => "starfield",
        BarEffect::Gradient => "gradient",
    }
}

fn keys_preset_name(p: KeysPreset) -> &'static str {
    match p {
        KeysPreset::Vim => "vim",
        KeysPreset::Tmux => "tmux",
        KeysPreset::Screen => "screen",
    }
}

fn tab_number_keys_name(t: TabNumberKeys) -> &'static str {
    match t {
        TabNumberKeys::Ctrl => "ctrl",
        TabNumberKeys::Alt => "alt",
        TabNumberKeys::CtrlShift => "ctrl-shift",
        TabNumberKeys::Off => "off",
    }
}

fn placement_name(p: Placement) -> &'static str {
    match p {
        Placement::Smart => "smart",
        Placement::Right => "right",
        Placement::Left => "left",
        Placement::Down => "down",
        Placement::Up => "up",
        Placement::Float => "float",
    }
}

fn spinner_name(s: BusySpinner) -> &'static str {
    match s {
        BusySpinner::None => "none",
        BusySpinner::Braille => "braille",
        BusySpinner::Circle => "circle",
        BusySpinner::Line => "line",
        BusySpinner::Dots => "dots",
    }
}

fn title_position_name(p: TitlePosition) -> &'static str {
    match p {
        TitlePosition::Top => "top",
        TitlePosition::Bottom => "bottom",
        TitlePosition::Hidden => "hidden",
    }
}

/// Every row of `section`, in display order.
fn fields(cfg: &Config, section: usize) -> Vec<Field> {
    match section {
        0 => {
            let g = &cfg.general;
            vec![
                text_f("shell", &g.shell),
                list_f("shell-args", &g.shell_args),
                bool_f("mouse", g.mouse),
                int_f("scrollback", g.scrollback as u64, 0, 1_000_000),
                bool_f("free-mode", g.free_mode),
                bool_f("focus-follows-mouse", g.focus_follows_mouse),
                bool_f("passthrough-images", g.passthrough_images),
                int_f("prefix-timeout-ms", g.prefix_timeout_ms, 0, 10_000),
                choice_f("keys-preset", KEYS_PRESETS, keys_preset_name(g.keys_preset)),
                bool_f("which-key", g.which_key),
                choice_f(
                    "tab-number-keys",
                    TAB_NUMBER_KEYS,
                    tab_number_keys_name(g.tab_number_keys),
                ),
                bool_f("clipboard", g.clipboard),
                bool_f("notifications", g.notifications),
                bool_f("progress-bar", g.progress_bar),
                bool_f("copy-mode", g.copy_mode),
                bool_f("remain-on-exit", g.remain_on_exit),
                list_f("update-environment", &g.update_environment),
                bool_f("debug", g.debug),
                bool_f("rewrap-prompt", g.rewrap_prompt),
            ]
        }
        1 => {
            let a = &cfg.appearance;
            vec![
                choice_f(
                    "border-style",
                    BORDER_STYLES,
                    border_style_name(a.border_style),
                ),
                colour_f("border", a.border),
                colour_f("border-focused", a.border_focused),
                colour_f("border-alert", a.border_alert),
                choice_f(
                    "title-position",
                    TITLE_POSITIONS,
                    title_position_name(a.title_position),
                ),
                bool_f("dim-unfocused", a.dim_unfocused),
                int_f("gap", a.gap as u64, 0, 8),
                bool_f("float-shadow", a.float_shadow),
            ]
        }
        2 => {
            let s = &cfg.status;
            // Both rows are independent: either, neither or both can be on.
            vec![
                bool_f("header.enabled", s.header.enabled),
                list_f("header.left", &s.header.left),
                list_f("header.center", &s.header.center),
                list_f("header.right", &s.header.right),
                bool_f("footer.enabled", s.footer.enabled),
                list_f("footer.left", &s.footer.left),
                list_f("footer.center", &s.footer.center),
                list_f("footer.right", &s.footer.right),
                colour_f("bg", s.bg),
                colour_f("fg", s.fg),
                colour_f("accent", s.accent),
                text_f("separator", &s.separator),
                text_f("time-format", &s.time_format),
                choice_f("effect", EFFECTS, effect_name(s.effect)),
            ]
        }
        3 => {
            let a = &cfg.agents;
            vec![
                bool_f("enabled", a.enabled),
                bool_f("bell-on-attention", a.bell_on_attention),
                choice_f("busy-spinner", SPINNERS, spinner_name(a.busy_spinner)),
                list_f("attention-patterns", &a.attention_patterns),
                list_f("busy-patterns", &a.busy_patterns),
                list_f("done-patterns", &a.done_patterns),
            ]
        }
        // A command row has no label, like a key row: its pattern is the
        // left-hand side.
        OPEN => std::iter::once(choice_f(
            "placement",
            PLACEMENTS,
            placement_name(cfg.open.placement),
        ))
        .chain(cfg.open.commands.iter().map(|(p, c)| Field {
            label: "",
            kind: Kind::Text,
            value: format!("{p} → {c}"),
        }))
        .chain([text_f("+ add extensions", "")])
        .collect(),
        // The resolved map, not `cfg.keys`: the latter holds only overrides and
        // is empty by default.
        KEYS => cfg
            .keymap()
            .0
            .iter()
            .map(|(b, a)| Field {
                label: "",
                kind: Kind::Text,
                value: format!("{b} → {a}"),
            })
            .collect(),
        _ => vec![],
    }
}

fn parse_bool(v: &str) -> bool {
    matches!(v.trim(), "true" | "yes" | "on" | "1")
}

fn parse_num(v: &str) -> Result<i64, String> {
    v.trim().parse::<i64>().map_err(|e| e.to_string())
}

fn parse_list(v: &str) -> Vec<String> {
    v.split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// Is this binding the user's, rather than the preset's? Parsed rather than
/// string-compared, so a hand-written `Ctrl+T Z` still matches.
fn overridden(cfg: &Config, b: &str) -> bool {
    let Ok(want) = b.parse::<Binding>() else {
        return false;
    };
    cfg.keys
        .keys()
        .any(|k| k.parse::<Binding>().is_ok_and(|p| p == want))
}

/// Row of the keys section that `b` occupies in the resolved map, if any.
fn key_row(cfg: &Config, b: &str) -> Option<usize> {
    let want = b.parse::<Binding>().ok()?;
    cfg.keymap().0.keys().position(|k| *k == want)
}

/// Bind `b` in place of every spelling of it. The config takes more than one,
/// and of two the last in the table wins.
fn bind(cfg: &mut Config, b: &str, action: &str) {
    cfg.keys
        .retain(|k, _| k.parse::<Binding>() != b.parse::<Binding>());
    cfg.keys.insert(b.to_string(), action.to_string());
}

/// Unbind `b`. Writes `"none"` rather than removing the override, because
/// removing it would restore the preset's binding instead of clearing it.
fn unbind(cfg: &mut Config, b: &str) {
    bind(cfg, b, "none");
}

/// Write `value` back into `cfg`. The inverse of [`fields`]; an `Err` is shown
/// to the user inline and nothing is written.
fn set(cfg: &mut Config, section: usize, index: usize, value: &str) -> Result<(), String> {
    match (section, index) {
        (0, 0) => cfg.general.shell = value.to_string(),
        (0, 1) => cfg.general.shell_args = parse_list(value),
        (0, 2) => cfg.general.mouse = parse_bool(value),
        (0, 3) => cfg.general.scrollback = parse_num(value)?.max(0) as usize,
        (0, 4) => cfg.general.free_mode = parse_bool(value),
        (0, 5) => cfg.general.focus_follows_mouse = parse_bool(value),
        (0, 6) => cfg.general.passthrough_images = parse_bool(value),
        (0, 7) => cfg.general.prefix_timeout_ms = parse_num(value)?.max(0) as u64,
        (0, 8) => {
            cfg.general.keys_preset = match value {
                "vim" => KeysPreset::Vim,
                "tmux" => KeysPreset::Tmux,
                "screen" => KeysPreset::Screen,
                other => return Err(format!("unknown keys preset: {other}")),
            }
        }
        (0, 9) => cfg.general.which_key = parse_bool(value),
        (0, 10) => {
            cfg.general.tab_number_keys = match value {
                "ctrl" => TabNumberKeys::Ctrl,
                "alt" => TabNumberKeys::Alt,
                "ctrl-shift" => TabNumberKeys::CtrlShift,
                "off" => TabNumberKeys::Off,
                other => return Err(format!("unknown tab number keys: {other}")),
            }
        }
        (0, 11) => cfg.general.clipboard = parse_bool(value),
        (0, 12) => cfg.general.notifications = parse_bool(value),
        (0, 13) => cfg.general.progress_bar = parse_bool(value),
        (0, 14) => cfg.general.copy_mode = parse_bool(value),
        (0, 15) => cfg.general.remain_on_exit = parse_bool(value),
        (0, 16) => cfg.general.update_environment = parse_list(value),
        (0, 17) => cfg.general.debug = parse_bool(value),
        (0, 18) => cfg.general.rewrap_prompt = parse_bool(value),

        (1, 0) => {
            cfg.appearance.border_style = match value {
                "curved" => BorderStyle::Curved,
                "square" => BorderStyle::Square,
                "heavy" => BorderStyle::Heavy,
                "double" => BorderStyle::Double,
                "dashed" => BorderStyle::Dashed,
                "divider" => BorderStyle::Divider,
                "none" => BorderStyle::None,
                other => return Err(format!("unknown border style: {other}")),
            }
        }
        (1, 1) => cfg.appearance.border = value.parse()?,
        (1, 2) => cfg.appearance.border_focused = value.parse()?,
        (1, 3) => cfg.appearance.border_alert = value.parse()?,
        (1, 4) => {
            cfg.appearance.title_position = match value {
                "top" => TitlePosition::Top,
                "bottom" => TitlePosition::Bottom,
                "hidden" => TitlePosition::Hidden,
                other => return Err(format!("unknown position: {other}")),
            }
        }
        (1, 5) => cfg.appearance.dim_unfocused = parse_bool(value),
        (1, 6) => cfg.appearance.gap = parse_num(value)?.clamp(0, u16::MAX as i64) as u16,
        (1, 7) => cfg.appearance.float_shadow = parse_bool(value),

        (2, 0) => cfg.status.header.enabled = parse_bool(value),
        (2, 1) => cfg.status.header.left = parse_list(value),
        (2, 2) => cfg.status.header.center = parse_list(value),
        (2, 3) => cfg.status.header.right = parse_list(value),
        (2, 4) => cfg.status.footer.enabled = parse_bool(value),
        (2, 5) => cfg.status.footer.left = parse_list(value),
        (2, 6) => cfg.status.footer.center = parse_list(value),
        (2, 7) => cfg.status.footer.right = parse_list(value),
        (2, 8) => cfg.status.bg = value.parse()?,
        (2, 9) => cfg.status.fg = value.parse()?,
        (2, 10) => cfg.status.accent = value.parse()?,
        (2, 11) => cfg.status.separator = value.to_string(),
        (2, 12) => cfg.status.time_format = value.to_string(),
        (2, 13) => {
            cfg.status.effect = match value {
                "flat" => BarEffect::Flat,
                "starfield" => BarEffect::Starfield,
                "gradient" => BarEffect::Gradient,
                other => return Err(format!("unknown effect: {other}")),
            }
        }

        (3, 0) => cfg.agents.enabled = parse_bool(value),
        (3, 1) => cfg.agents.bell_on_attention = parse_bool(value),
        (3, 2) => {
            cfg.agents.busy_spinner = match value {
                "none" => BusySpinner::None,
                "braille" => BusySpinner::Braille,
                "circle" => BusySpinner::Circle,
                "line" => BusySpinner::Line,
                "dots" => BusySpinner::Dots,
                other => return Err(format!("unknown spinner: {other}")),
            }
        }
        (3, 3) => cfg.agents.attention_patterns = parse_list(value),
        (3, 4) => cfg.agents.busy_patterns = parse_list(value),
        (3, 5) => cfg.agents.done_patterns = parse_list(value),
        (OPEN, 0) => {
            cfg.open.placement = match value {
                "smart" => Placement::Smart,
                "right" => Placement::Right,
                "left" => Placement::Left,
                "down" => Placement::Down,
                "up" => Placement::Up,
                "float" => Placement::Float,
                other => return Err(format!("unknown placement: {other}")),
            }
        }
        // A command row, or the add row after them. Clearing a row removes
        // it; the add row left empty adds nothing.
        (OPEN, i) => {
            let old = cfg.open.commands.keys().nth(i - 1).cloned();
            if old.is_none() && i - 1 != cfg.open.commands.len() {
                return Err("no such field".into());
            }
            let value = value.trim();
            if value.is_empty() {
                if let Some(old) = old {
                    cfg.open.commands.remove(&old);
                }
                return Ok(());
            }
            let (p, c) = value
                .split_once('→')
                .map(|(p, c)| (p.trim(), c.trim()))
                .filter(|(p, c)| !p.is_empty() && !c.is_empty())
                .ok_or("expected `extensions → command`, like `.md → glow -p {}`")?;
            if old.as_deref() != Some(p) && cfg.open.commands.contains_key(p) {
                return Err(format!("{p} already has a command"));
            }
            if let Some(old) = old {
                cfg.open.commands.remove(&old);
            }
            cfg.open.commands.insert(p.to_string(), c.to_string());
        }

        (KEYS, i) => {
            let (map, _) = cfg.keymap();
            let old = map
                .keys()
                .nth(i)
                .map(|b| b.to_string())
                .ok_or_else(|| "no such binding".to_string())?;
            let (b, a) = value
                .split_once('→')
                .ok_or_else(|| "expected `binding → action`".to_string())?;
            let (b, a) = (b.trim(), a.trim());
            let binding = b.parse::<Binding>()?;
            let action = a.parse::<Action>()?;
            if b != old && map.contains_key(&binding) {
                return Err(format!("{b} is already bound"));
            }
            // Re-stating what the preset already says needs no override.
            if b == old && map.get(&binding) == Some(&action) {
                return Ok(());
            }
            if b != old {
                unbind(cfg, &old);
            }
            bind(cfg, b, a);
        }
        _ => return Err("no such field".into()),
    }
    Ok(())
}

// ----------------------------------------------------------------- geometry

/// Where the pieces of the panel land. Shared by `draw` and `on_mouse` so a
/// click always hits the row the user is looking at.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Geom {
    sections: Rect,
    /// Rows available for fields (footer and error line excluded).
    fields: Rect,
    error_y: u16,
}

/// `area` is the whole panel; the modal chrome owns the border and the hint
/// row, and the bottom row of what is left is the error line.
fn geometry(area: Rect) -> Geom {
    let inner = crate::app::modal_content(area);
    let sec_w = inner.w.min(16);
    // A column of air each side of the rule between the two panes.
    let fx = inner.x.saturating_add(sec_w).saturating_add(3);
    let fw = inner.right().saturating_sub(fx);
    let rows = inner.h.saturating_sub(1);
    Geom {
        sections: Rect::new(inner.x, inner.y, sec_w, rows),
        fields: Rect::new(fx, inner.y, fw, rows),
        error_y: inner.y.saturating_add(rows),
    }
}

// ------------------------------------------------------------------- state

#[derive(Debug, Clone, PartialEq, Eq)]
enum Edit {
    None,
    /// Text/colour/number/list buffer for the selected row.
    Buffer(LineEdit),
    /// A colour row: the swatch/hex/channel picker owns the editing.
    Colour(Box<Picker>),
    /// Waiting for a key to rebind the selected row.
    Capture,
    /// Waiting for a key for a brand new binding.
    CaptureNew,
    /// Got the key, now choosing the action.
    PickAction {
        chord: String,
        filter: LineEdit,
        sel: usize,
    },
    /// The open section's picker: a file type first (`pattern` is `None`),
    /// then the command for it, from `cmds`.
    PickOpen {
        pattern: Option<String>,
        cmds: Vec<String>,
        filter: LineEdit,
        sel: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    Sections,
    Fields,
}

/// The settings overlay.
#[derive(Debug, Clone)]
pub struct Settings {
    section: usize,
    row: usize,
    focus: Focus,
    /// Wheel scroll offset; clamped to keep the selected row visible.
    scroll: usize,
    edit: Edit,
    error: Option<String>,
    /// What the last save did, on the error line until the next key.
    notice: Option<String>,
    /// The config as last saved, once a key or click may have changed it.
    base: Option<Box<Config>>,
}

impl Default for Settings {
    fn default() -> Self {
        Self::new()
    }
}

impl Settings {
    pub fn new() -> Settings {
        Settings {
            section: 0,
            row: 0,
            focus: Focus::Sections,
            scroll: 0,
            edit: Edit::None,
            error: None,
            notice: None,
            base: None,
        }
    }

    /// The config to save the changes against, if there are any.
    pub fn unsaved(&self, cfg: &Config) -> Option<&Config> {
        self.base.as_deref().filter(|b| *b != cfg)
    }

    /// Mid edit, when the live config may hold a preview.
    pub fn editing(&self) -> bool {
        self.edit != Edit::None
    }

    /// Editing text, so a letter is a letter and not a command or a binding.
    pub fn typing(&self) -> bool {
        !matches!(self.edit, Edit::None | Edit::Capture | Edit::CaptureNew)
    }

    /// Scroll offset actually used, given a viewport of `rows` for `total` rows.
    fn eff_scroll(&self, rows: usize, total: usize) -> usize {
        if rows == 0 {
            return 0;
        }
        let max = total.saturating_sub(rows);
        let mut s = self.scroll.min(max);
        if self.row < s {
            s = self.row;
        } else if self.row >= s + rows {
            s = self.row + 1 - rows;
        }
        s
    }

    // ------------------------------------------------------------- keyboard

    /// Show how an [`Outcome::Save`] went: where it wrote, or why it failed.
    pub fn saved(&mut self, result: Result<String, String>) {
        match result {
            Ok(m) => {
                self.notice = Some(m);
                self.base = None;
            }
            Err(e) => self.error = Some(e),
        }
    }

    pub fn on_key(&mut self, ev: KeyEvent, cfg: &mut Config) -> Outcome {
        self.notice = None;
        self.base.get_or_insert_with(|| Box::new(cfg.clone()));
        match self.edit.clone() {
            Edit::Buffer(buf) => self.key_buffer(ev, cfg, buf),
            Edit::Colour(p) => self.key_colour(ev, cfg, p),
            Edit::Capture => self.key_capture(ev, cfg),
            Edit::CaptureNew => self.key_capture_new(ev, cfg),
            Edit::PickAction { chord, filter, sel } => self.key_pick(ev, cfg, chord, filter, sel),
            Edit::PickOpen {
                pattern,
                cmds,
                filter,
                sel,
            } => self.key_pick_open(ev, cfg, pattern, cmds, filter, sel),
            Edit::None => self.key_normal(ev, cfg),
        }
    }

    fn key_normal(&mut self, ev: KeyEvent, cfg: &mut Config) -> Outcome {
        let fs = fields(cfg, self.section);
        self.row = self.row.min(fs.len().saturating_sub(1));
        let kind = fs.get(self.row).map(|f| f.kind.clone());

        match ev.code {
            // Esc goes back one level: an edit, then the fields, then the
            // panel, so it never closes more than the user is looking at.
            KeyCode::Esc if self.focus == Focus::Fields => {
                self.focus = Focus::Sections;
                self.error = None;
            }
            KeyCode::Esc => return Outcome::Close,
            KeyCode::Char('s') => return Outcome::Save,
            KeyCode::Tab | KeyCode::BackTab => {
                self.focus = match self.focus {
                    Focus::Sections => Focus::Fields,
                    Focus::Fields => Focus::Sections,
                };
            }
            KeyCode::Up | KeyCode::Char('k') => match self.focus {
                Focus::Sections => {
                    self.section = self.section.saturating_sub(1);
                    self.row = 0;
                    self.scroll = 0;
                }
                Focus::Fields => self.row = self.row.saturating_sub(1),
            },
            KeyCode::Down | KeyCode::Char('j') => match self.focus {
                Focus::Sections => {
                    self.section = (self.section + 1).min(SECTIONS.len() - 1);
                    self.row = 0;
                    self.scroll = 0;
                }
                Focus::Fields => {
                    if self.row + 1 < fs.len() {
                        self.row += 1;
                    }
                }
            },
            // The arrows only ever move, whatever kind of row is selected, so
            // left always leads back to the sections.
            KeyCode::Left => self.focus = Focus::Sections,
            KeyCode::Right => self.focus = Focus::Fields,
            KeyCode::Home if self.focus == Focus::Fields => self.row = 0,
            KeyCode::End if self.focus == Focus::Fields => self.row = fs.len().saturating_sub(1),
            KeyCode::Char(ch @ ('-' | '+' | '=')) if self.focus == Focus::Fields => {
                let delta = if ch == '-' { -1 } else { 1 };
                match kind {
                    Some(Kind::Choice(opts)) => return self.cycle(cfg, opts, delta),
                    Some(Kind::Int { min, max }) => return self.bump(cfg, min, max, delta as i64),
                    _ => {}
                }
            }
            KeyCode::Char(' ') | KeyCode::Enter => {
                if self.focus == Focus::Sections {
                    self.focus = Focus::Fields;
                    return Outcome::Continue;
                }
                self.error = None;
                match kind {
                    Some(Kind::Bool) => {
                        let now = fs[self.row].value == "true";
                        let v = (!now).to_string();
                        return self.apply(cfg, &v);
                    }
                    Some(Kind::Choice(opts)) => return self.cycle(cfg, opts, 1),
                    Some(Kind::Colour) => {
                        self.edit = Edit::Colour(Box::new(Picker::new(&fs[self.row].value)))
                    }
                    Some(_) if self.section == KEYS => self.edit = Edit::Capture,
                    Some(_) if self.section == OPEN => {
                        let pattern = cfg.open.commands.keys().nth(self.row - 1).cloned();
                        self.start_open_pick(cfg, pattern);
                    }
                    Some(_) => self.edit = Edit::Buffer(LineEdit::new(fs[self.row].value.clone())),
                    None => {}
                }
            }
            // No row is highlighted while the sections have the focus.
            KeyCode::Char('d') if self.focus == Focus::Sections => {}
            KeyCode::Char('d') if self.section == KEYS => {
                if let Some(b) = cfg.keymap().0.keys().nth(self.row).map(|b| b.to_string()) {
                    unbind(cfg, &b);
                    self.row = self.row.min(fields(cfg, KEYS).len().saturating_sub(1));
                    return Outcome::Apply;
                }
            }
            KeyCode::Char('d')
                if self.section == OPEN && self.row > 0 && self.row < fs.len() - 1 =>
            {
                return self.apply(cfg, "");
            }
            KeyCode::Char('a') if self.section == OPEN => {
                self.error = None;
                self.focus = Focus::Fields;
                self.row = fs.len() - 1;
                self.start_open_pick(cfg, None);
            }
            KeyCode::Char('a') if self.section == KEYS => {
                self.error = None;
                self.edit = Edit::CaptureNew;
            }
            _ => {}
        }
        Outcome::Continue
    }

    /// Step a `Choice` field by `delta`, wrapping.
    fn cycle(&mut self, cfg: &mut Config, opts: &[&str], delta: isize) -> Outcome {
        let cur = fields(cfg, self.section)[self.row].value.clone();
        let at = opts.iter().position(|o| *o == cur).unwrap_or(0) as isize;
        let n = opts.len() as isize;
        let next = opts[(at + delta).rem_euclid(n) as usize].to_string();
        self.apply(cfg, &next)
    }

    /// Step an `Int` field, clamped to its range.
    fn bump(&mut self, cfg: &mut Config, min: i64, max: i64, delta: i64) -> Outcome {
        let cur: i64 = fields(cfg, self.section)[self.row]
            .value
            .parse()
            .unwrap_or(min);
        let step = ((max - min) / 100).max(1);
        let next = (cur + delta * step).clamp(min, max);
        self.apply(cfg, &next.to_string())
    }

    /// Apply a value to the selected row, recording any error inline.
    fn apply(&mut self, cfg: &mut Config, value: &str) -> Outcome {
        match set(cfg, self.section, self.row, value) {
            Ok(()) => {
                self.error = None;
                Outcome::Apply
            }
            Err(e) => {
                self.error = Some(e);
                Outcome::Continue
            }
        }
    }

    fn key_buffer(&mut self, ev: KeyEvent, cfg: &mut Config, mut buf: LineEdit) -> Outcome {
        if buf.key(ev) {
            self.edit = Edit::Buffer(buf);
            return Outcome::Continue;
        }
        match ev.code {
            KeyCode::Esc => {
                self.edit = Edit::None;
                self.error = None;
            }
            // Tab and the arrows commit and move on, as in a spreadsheet, so
            // moving away from a row never drops what was typed in it.
            KeyCode::Enter | KeyCode::Tab | KeyCode::BackTab | KeyCode::Up | KeyCode::Down => {
                let done = match fields(cfg, self.section).into_iter().nth(self.row) {
                    // Writing it back is not always a no-op: a list splits at
                    // a comma inside an item.
                    Some(f) if f.value == buf.text() => Ok(()),
                    Some(Field {
                        kind: Kind::Int { min, max },
                        ..
                    }) => parse_num(buf.text()).and_then(|n| {
                        let n = n.clamp(min, max).to_string();
                        set(cfg, self.section, self.row, &n)
                    }),
                    _ => set(cfg, self.section, self.row, buf.text()),
                };
                match done {
                    Ok(()) => {
                        self.edit = Edit::None;
                        self.error = None;
                        let last = fields(cfg, self.section).len().saturating_sub(1);
                        match ev.code {
                            KeyCode::Tab | KeyCode::BackTab => self.focus = Focus::Sections,
                            KeyCode::Up => self.row = self.row.saturating_sub(1),
                            KeyCode::Down => self.row = (self.row + 1).min(last),
                            _ => {}
                        }
                        return Outcome::Apply;
                    }
                    Err(e) => self.error = Some(e),
                }
            }
            _ => {}
        }
        Outcome::Continue
    }

    /// The picker edits the live config on every keystroke, so the panel
    /// itself recolours as you browse; cancelling writes the old text back.
    fn key_colour(&mut self, ev: KeyEvent, cfg: &mut Config, mut p: Box<Picker>) -> Outcome {
        let out = p.on_key(ev);
        let value = match out {
            color_picker::Outcome::Cancel => p.previous().to_string(),
            _ => p.value(),
        };
        if out == color_picker::Outcome::Continue {
            self.edit = Edit::Colour(p);
        } else {
            self.edit = Edit::None;
        }
        self.apply(cfg, &value)
    }

    fn key_capture(&mut self, ev: KeyEvent, cfg: &mut Config) -> Outcome {
        self.edit = Edit::None;
        if ev.code == KeyCode::Esc {
            return Outcome::Continue;
        }
        let Some((mut b, action)) = cfg.keymap().0.into_iter().nth(self.row) else {
            return Outcome::Continue;
        };
        // One press is one chord, so a prefix before it stays.
        if let Some(last) = b.0.last_mut() {
            *last = Chord::from_event(ev);
        }
        let b = b.to_string();
        let out = self.apply(cfg, &format!("{b} → {action}"));
        if out == Outcome::Apply {
            // The map is sorted by binding, so the row may have moved.
            if let Some(i) = key_row(cfg, &b) {
                self.row = i;
            }
        }
        out
    }

    fn key_capture_new(&mut self, ev: KeyEvent, cfg: &mut Config) -> Outcome {
        if ev.code == KeyCode::Esc {
            self.edit = Edit::None;
            return Outcome::Continue;
        }
        let chord = Chord::from_event(ev).to_string();
        if key_row(cfg, &chord).is_some() {
            self.edit = Edit::None;
            self.error = Some(format!("{chord} is already bound"));
            return Outcome::Continue;
        }
        self.edit = Edit::PickAction {
            chord,
            filter: LineEdit::default(),
            sel: 0,
        };
        Outcome::Continue
    }

    fn key_pick(
        &mut self,
        ev: KeyEvent,
        cfg: &mut Config,
        chord: String,
        mut filter: LineEdit,
        mut sel: usize,
    ) -> Outcome {
        let matches = filtered_actions(filter.text());
        if filter.key(ev) {
            self.edit = Edit::PickAction {
                chord,
                filter,
                sel: 0,
            };
            return Outcome::Continue;
        }
        match ev.code {
            KeyCode::Esc => self.edit = Edit::None,
            KeyCode::Up => sel = sel.saturating_sub(1),
            KeyCode::Down => sel = (sel + 1).min(matches.len().saturating_sub(1)),
            KeyCode::Enter => {
                self.edit = Edit::None;
                if let Some(a) = matches.get(sel) {
                    bind(cfg, &chord, a);
                    if let Some(i) = key_row(cfg, &chord) {
                        self.section = KEYS;
                        self.row = i;
                    }
                    self.error = None;
                    return Outcome::Apply;
                }
                return Outcome::Continue;
            }
            _ => {}
        }
        if self.edit != Edit::None {
            self.edit = Edit::PickAction { chord, filter, sel };
        }
        Outcome::Continue
    }

    /// Pick a file type to add (`None`), or a new command for `pattern`.
    fn start_open_pick(&mut self, cfg: &Config, pattern: Option<String>) {
        let cmds = match &pattern {
            Some(p) => viewers_for(p, cfg.open.commands.get(p).map(String::as_str)),
            None => vec![],
        };
        self.edit = Edit::PickOpen {
            pattern,
            cmds,
            filter: LineEdit::default(),
            sel: 0,
        };
    }

    fn key_pick_open(
        &mut self,
        ev: KeyEvent,
        cfg: &mut Config,
        pattern: Option<String>,
        cmds: Vec<String>,
        mut filter: LineEdit,
        mut sel: usize,
    ) -> Outcome {
        let choices = open_choices(pattern.as_deref(), &cmds, filter.text());
        if filter.key(ev) {
            sel = 0;
        } else {
            match ev.code {
                KeyCode::Esc => {
                    self.edit = Edit::None;
                    return Outcome::Continue;
                }
                KeyCode::Up => sel = sel.saturating_sub(1),
                KeyCode::Down => sel = (sel + 1).min(choices.len().saturating_sub(1)),
                KeyCode::Enter => {
                    let Some((_, v)) = choices.get(sel) else {
                        return Outcome::Continue;
                    };
                    let Some(p) = pattern else {
                        // A file type: now its command.
                        self.start_open_pick(cfg, Some(v.clone()));
                        return Outcome::Continue;
                    };
                    self.edit = Edit::None;
                    self.error = None;
                    cfg.open.commands.insert(p.clone(), v.clone());
                    if let Some(i) = cfg.open.commands.keys().position(|k| *k == p) {
                        self.row = i + 1;
                    }
                    return Outcome::Apply;
                }
                _ => {}
            }
        }
        self.edit = Edit::PickOpen {
            pattern,
            cmds,
            filter,
            sel,
        };
        Outcome::Continue
    }

    // ---------------------------------------------------------------- mouse

    pub fn on_mouse(&mut self, ev: MouseEvent, area: Rect, cfg: &mut Config) -> Outcome {
        self.base.get_or_insert_with(|| Box::new(cfg.clone()));
        let g = geometry(area);
        let rows = g.fields.h as usize;
        let total = fields(cfg, self.section).len();
        match ev.kind {
            MouseEventKind::ScrollUp => {
                self.scroll = self.scroll.saturating_sub(1);
            }
            MouseEventKind::ScrollDown => {
                self.scroll = (self.scroll + 1).min(total.saturating_sub(rows));
            }
            // Dragging across the grid of colours previews each one it
            // crosses, so the picker sees a held button too.
            MouseEventKind::Down(MouseButton::Left) | MouseEventKind::Drag(MouseButton::Left)
                if matches!(self.edit, Edit::Colour(_)) =>
            {
                let Edit::Colour(p) = &mut self.edit else {
                    return Outcome::Continue;
                };
                let mut p = p.clone();
                p.on_mouse(ev, picker_rect(g.fields));
                let value = p.value();
                self.edit = Edit::Colour(p);
                return self.apply(cfg, &value);
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if self.editing() {
                    return Outcome::Continue;
                }
                if g.sections.contains(ev.column, ev.row) {
                    let i = (ev.row - g.sections.y) as usize;
                    if i < SECTIONS.len() {
                        self.focus = Focus::Sections;
                        self.section = i;
                        self.row = 0;
                        self.scroll = 0;
                    }
                } else if g.fields.contains(ev.column, ev.row) {
                    let i = self.eff_scroll(rows, total) + (ev.row - g.fields.y) as usize;
                    if i < total {
                        self.focus = Focus::Fields;
                        self.row = i;
                        self.error = None;
                        if fields(cfg, self.section)[i].kind == Kind::Bool {
                            let now = fields(cfg, self.section)[i].value == "true";
                            let v = (!now).to_string();
                            return self.apply(cfg, &v);
                        }
                    }
                }
            }
            _ => {}
        }
        Outcome::Continue
    }

    // ----------------------------------------------------------------- draw

    pub fn draw(&self, buf: &mut Buffer, area: Rect, cfg: &Config) {
        if area.w < 4 || area.h < 3 {
            return;
        }
        // Every write resets its cell, so the ground has to be repainted with
        // each of them or the panel ends up full of holes.
        let base = Style::default()
            .fg(cfg.status.fg.into())
            .bg(crate::app::modal_bg(cfg));
        crate::app::modal(buf, area, "Settings", self.hint(), cfg);
        let g = geometry(area);

        let accent: Color = cfg.status.accent.into();
        let chip = base.fg(cfg.status.bg.into()).bg(accent);
        for (i, name) in SECTIONS.iter().enumerate() {
            let y = g.sections.y + i as u16;
            if y >= g.sections.bottom() {
                break;
            }
            // The current section wears an accent bar; with the focus on
            // this column it becomes a filled chip, like the selected field.
            let current = i == self.section;
            let focused = current && self.focus == Focus::Sections;
            let style = match (current, focused) {
                (_, true) => chip.add_modifier(Modifier::BOLD),
                (true, _) => base.add_modifier(Modifier::BOLD),
                _ => base,
            };
            let text = format!(" {:<width$}", name, width = g.sections.w as usize);
            put(buf, g.sections.x, y, &text, g.sections.w, style);
            if current && !focused {
                put(buf, g.sections.x, y, "▌", 1, style.fg(accent));
            }
        }
        let rule = base.add_modifier(Modifier::DIM);
        for y in g.sections.y..g.sections.bottom() {
            put(buf, g.sections.right() + 1, y, "│", 1, rule);
        }

        if let Edit::PickAction { filter, sel, .. } = &self.edit {
            let items = filtered_actions(filter.text());
            draw_picker(buf, g.fields, "action: ", filter, &items, *sel, base);
        } else if let Edit::PickOpen {
            pattern,
            cmds,
            filter,
            sel,
        } = &self.edit
        {
            let prompt = match pattern {
                None => "extensions: ".to_string(),
                Some(p) => format!("open {p} with: "),
            };
            let items: Vec<String> = open_choices(pattern.as_deref(), cmds, filter.text())
                .into_iter()
                .map(|(shown, _)| shown)
                .collect();
            draw_picker(buf, g.fields, &prompt, filter, &items, *sel, base);
        } else if let Edit::Colour(p) = &self.edit {
            let label = fields(cfg, self.section)
                .get(self.row)
                .map_or(String::new(), |f| f.label.to_string());
            put(buf, g.fields.x, g.fields.y, &label, g.fields.w, base);
            p.draw(buf, picker_rect(g.fields), cfg);
        } else if self.section == ABOUT {
            let r = g.fields;
            let dim = base.add_modifier(Modifier::DIM);
            put(
                buf,
                r.x + 1,
                r.y,
                "ttmux",
                r.w,
                base.fg(accent).add_modifier(Modifier::BOLD),
            );
            put(
                buf,
                r.x + 1,
                r.y + 1,
                "a modern terminal multiplexer",
                r.w,
                dim,
            );
            let rows = [
                ("version", env!("CARGO_PKG_VERSION"), base),
                (
                    "source",
                    env!("CARGO_PKG_REPOSITORY"),
                    base.add_modifier(Modifier::UNDERLINED),
                ),
                ("license", env!("CARGO_PKG_LICENSE"), base),
            ];
            for (i, (label, value, style)) in rows.into_iter().enumerate() {
                let y = r.y + 3 + i as u16;
                if y >= r.bottom() {
                    break;
                }
                put_row(buf, r, y, label, &[(value.to_string(), style)], base, dim);
            }
        } else {
            self.draw_fields(buf, g.fields, cfg, base);
        }

        let line = match (&self.error, &self.notice) {
            (Some(e), _) => Some((e, base.fg(Color::Red))),
            (None, Some(n)) => Some((n, base.fg(accent))),
            _ => None,
        };
        if let Some((text, style)) = line {
            put(buf, g.fields.x, g.error_y, text, g.fields.w, style);
        }
    }

    /// What the modal chrome prints along the bottom.
    fn hint(&self) -> &'static str {
        match self.edit {
            Edit::Capture | Edit::CaptureNew => "press a key, Esc to cancel",
            Edit::Buffer(_) => "type to edit, Enter, Tab or ↑↓ to keep, Esc to cancel",
            Edit::Colour(_) => "↑↓←→ to pick, Tab for hex/RGB, Enter to accept, Esc to cancel",
            Edit::PickAction { .. } => "type to filter, ↑↓ to select, Enter to bind, Esc to cancel",
            Edit::PickOpen { pattern: None, .. } => {
                "type extensions like md or ts,js, Enter to go on, Esc to cancel"
            }
            Edit::PickOpen { .. } => "pick one or type a command, {} is the file, Esc to cancel",
            Edit::None if self.focus == Focus::Sections => {
                "↑↓ to move, → to open, saved as you go, Esc to close"
            }
            Edit::None if self.section == OPEN => {
                "↑↓ to move, Enter to change, a to add, d to delete, Esc to go back"
            }
            Edit::None => "↑↓ to move, Enter to change, -/+ to step, ← or Esc to go back",
        }
    }

    fn draw_fields(&self, buf: &mut Buffer, r: Rect, cfg: &Config, base: Style) {
        let fs = fields(cfg, self.section);
        let rows = r.h as usize;
        let scroll = self.eff_scroll(rows, fs.len());
        for (i, f) in fs.iter().enumerate().skip(scroll).take(rows) {
            let y = r.y + (i - scroll) as u16;
            let selected = i == self.row && self.focus == Focus::Fields;
            let (label, mut value) = match f.label {
                // Key rows: `*` marks a binding the user changed, so preset
                // defaults are still tellable at a glance.
                "" if self.section == OPEN => match f.value.split_once('→') {
                    Some((p, c)) => (p.trim().to_string(), c.trim().to_string()),
                    None => (f.value.clone(), String::new()),
                },
                "" => match f.value.split_once('→') {
                    Some((b, a)) => {
                        let b = b.trim();
                        let mark = if self.section == KEYS && overridden(cfg, b) {
                            '*'
                        } else {
                            ' '
                        };
                        (format!("{mark}{b}"), a.trim().to_string())
                    }
                    None => (f.value.clone(), String::new()),
                },
                l => (l.to_string(), f.value.clone()),
            };
            let sel = base.fg(cfg.status.bg.into()).bg(cfg.status.accent.into());
            let style = if selected { sel } else { base };
            let editing = selected && matches!(self.edit, Edit::Buffer(_) | Edit::Capture);
            let mut segs: Vec<(String, Style)> = vec![];
            match (&self.edit, &f.kind) {
                (Edit::Buffer(b), _) if editing => value = b.text().to_string(),
                (Edit::Capture, _) if editing => value = "press a key…".into(),
                // The colour itself, beside its name: a hex code is not a
                // colour anyone can see.
                (_, Kind::Colour) => {
                    if let Ok(Rgb(c)) = value.parse::<Rgb>() {
                        if c != Color::Reset {
                            segs.push(("██ ".into(), style.fg(c)));
                        }
                    }
                }
                (_, Kind::Bool) => {
                    let on = value == "true";
                    let dot = if on { "● " } else { "○ " };
                    let dot_style = if on && !selected {
                        style.fg(cfg.status.accent.into())
                    } else {
                        style
                    };
                    segs.push((dot.into(), dot_style));
                    value = if on { "on" } else { "off" }.into();
                }
                // Marks the selected choice as one of several.
                (_, Kind::Choice(_)) if selected => value = format!("‹ {value} ›"),
                _ => {}
            }
            segs.push((value, style));
            let dots = if selected {
                style
            } else {
                base.add_modifier(Modifier::DIM)
            };
            let vx = put_row(buf, r, y, &label, &segs, style, dots);
            if let (Edit::Buffer(b), true) = (&self.edit, editing) {
                b.draw_caret(buf, vx, y, r.right());
            }
        }
    }
}

/// A prompt with what was typed, and the choices under it.
fn draw_picker(
    buf: &mut Buffer,
    r: Rect,
    prompt: &str,
    filter: &LineEdit,
    items: &[String],
    sel: usize,
    base: Style,
) {
    put(
        buf,
        r.x,
        r.y,
        &format!("{prompt}{}", filter.text()),
        r.w,
        base,
    );
    let x = r.x + prompt.chars().count() as u16;
    filter.draw_caret(buf, x, r.y, r.right());
    // Scroll just far enough to keep the selection on screen.
    let room = r.h.saturating_sub(1) as usize;
    let first = (sel + 1).saturating_sub(room);
    for (i, a) in items.iter().enumerate().skip(first).take(room) {
        let style = if i == sel {
            base.add_modifier(Modifier::REVERSED)
        } else {
            base
        };
        put(buf, r.x, r.y + 1 + (i - first) as u16, a, r.w, style);
    }
}

/// The picker's rect inside the field column: one row down, under the
/// label of the row being edited. Shared by `draw` and `on_mouse`.
fn picker_rect(fields: Rect) -> Rect {
    Rect::new(
        fields.x,
        fields.y.saturating_add(1),
        fields.w,
        fields.h.saturating_sub(1),
    )
}

/// One row of `r`: `label · · · value`, the value flush right and the whole
/// width painted with `style`. A value too long to fit follows the label.
/// Returns the column the value starts at.
fn put_row(
    buf: &mut Buffer,
    r: Rect,
    y: u16,
    label: &str,
    value: &[(String, Style)],
    style: Style,
    dots: Style,
) -> u16 {
    put(buf, r.x, y, &" ".repeat(r.w as usize), r.w, style);
    let lw = label.chars().count() as u16;
    let vw: u16 = value.iter().map(|(s, _)| s.chars().count() as u16).sum();
    put(buf, r.x + 1, y, label, r.w.saturating_sub(1), style);
    let after = r.x + 1 + lw + 1;
    let vx = r.right().saturating_sub(1 + vw).max(after);
    // Dots on even columns only, so rows line their leaders up.
    let end = if vw == 0 { after } else { vx.saturating_sub(1) };
    for x in (after + 1..end).filter(|x| x % 2 == 0) {
        put(buf, x, y, "·", 1, dots);
    }
    let mut x = vx;
    for (text, s) in value {
        put(buf, x, y, text, r.right().saturating_sub(x), *s);
        x = x.saturating_add(text.chars().count() as u16);
    }
    vx
}

fn filtered_actions(filter: &str) -> Vec<String> {
    let f = filter.trim().to_ascii_lowercase();
    ALL_ACTIONS
        .iter()
        .map(|a| a.to_string())
        .filter(|s| f.is_empty() || s.to_ascii_lowercase().contains(&f))
        .collect()
}

/// Heavy border, matching the help overlay: the heavy stroke marks a panel
/// as an overlay rather than a pane.
/// Clipped single-line write. Never panics on a small buffer.
///
/// ponytail: one column per char; wide (CJK) glyphs would need unicode-width.
pub(crate) fn put(buf: &mut Buffer, x: u16, y: u16, s: &str, max: u16, style: Style) {
    let a = buf.area;
    if y < a.y || y >= a.bottom() || max == 0 {
        return;
    }
    let limit = x.saturating_add(max).min(a.right());
    let mut cx = x;
    for ch in s.chars() {
        if cx >= limit {
            break;
        }
        if cx >= a.x {
            if let Some(cell) = buf.cell_mut((cx, y)) {
                cell.reset();
                cell.set_char(ch);
                cell.set_style(style);
            }
        }
        cx = cx.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;
    use ratatui::layout::Rect as TRect;

    fn k(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }
    fn c(ch: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)
    }

    /// Jump straight at a field by label, the way the user would arrow to it.
    fn goto(s: &mut Settings, cfg: &Config, section: usize, label: &str) {
        s.section = section;
        s.focus = Focus::Fields;
        s.row = fields(cfg, section)
            .iter()
            .position(|f| f.label == label)
            .unwrap_or_else(|| panic!("no field {label}"));
    }

    fn type_str(s: &mut Settings, cfg: &mut Config, text: &str) {
        for ch in text.chars() {
            s.on_key(c(ch), cfg);
        }
    }

    /// Row index of `b` in the keys section.
    fn krow(cfg: &Config, b: &str) -> usize {
        key_row(cfg, b).unwrap_or_else(|| panic!("no binding {b}"))
    }

    fn text_of(buf: &Buffer, w: u16, h: u16) -> String {
        (0..h)
            .map(|y| {
                (0..w)
                    .map(|x| buf.cell((x, y)).unwrap().symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn click(col: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: col,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn space_toggles_a_bool_and_applies() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        goto(&mut s, &cfg, 0, "mouse");
        assert!(cfg.general.mouse);
        assert_eq!(s.on_key(k(KeyCode::Char(' ')), &mut cfg), Outcome::Apply);
        assert!(!cfg.general.mouse);
        assert_eq!(s.on_key(k(KeyCode::Enter), &mut cfg), Outcome::Apply);
        assert!(cfg.general.mouse);
    }

    #[test]
    fn int_field_steps_and_clamps() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        goto(&mut s, &cfg, 0, "scrollback");
        s.on_key(c('+'), &mut cfg);
        assert!(cfg.general.scrollback > 10_000);

        cfg.general.scrollback = 1_000_000;
        s.on_key(c('+'), &mut cfg);
        assert_eq!(cfg.general.scrollback, 1_000_000);

        cfg.general.scrollback = 0;
        s.on_key(c('-'), &mut cfg);
        assert_eq!(cfg.general.scrollback, 0);
    }

    #[test]
    fn a_typed_number_is_held_to_the_range_of_its_row() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        for (typed, want) in [("999", 8), ("-5", 0), ("3", 3)] {
            goto(&mut s, &cfg, 1, "gap");
            s.on_key(k(KeyCode::Enter), &mut cfg);
            s.on_key(k(KeyCode::Backspace), &mut cfg);
            type_str(&mut s, &mut cfg, typed);
            assert_eq!(s.on_key(k(KeyCode::Enter), &mut cfg), Outcome::Apply);
            assert_eq!(cfg.appearance.gap, want, "typed {typed}");
        }
    }

    #[test]
    fn choice_cycles_and_wraps() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        goto(&mut s, &cfg, 1, "border-style");
        let seen: Vec<BorderStyle> = (0..6)
            .map(|_| {
                s.on_key(c('+'), &mut cfg);
                cfg.appearance.border_style
            })
            .collect();
        assert_eq!(
            seen,
            vec![
                BorderStyle::Square,
                BorderStyle::Heavy,
                BorderStyle::Double,
                BorderStyle::Dashed,
                BorderStyle::Divider,
                BorderStyle::None,
            ]
        );
        s.on_key(c('+'), &mut cfg);
        assert_eq!(cfg.appearance.border_style, BorderStyle::Curved);
        s.on_key(c('-'), &mut cfg);
        assert_eq!(cfg.appearance.border_style, BorderStyle::None);
    }

    #[test]
    fn the_picker_ignores_hex_that_does_not_parse() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        goto(&mut s, &cfg, 1, "border");
        s.on_key(k(KeyCode::Enter), &mut cfg);
        s.on_key(k(KeyCode::Tab), &mut cfg);
        for _ in 0..8 {
            s.on_key(k(KeyCode::Backspace), &mut cfg);
        }
        type_str(&mut s, &mut cfg, "#ff0000");
        assert_eq!(s.on_key(k(KeyCode::Enter), &mut cfg), Outcome::Apply);
        assert_eq!(cfg.appearance.border.to_string(), "#ff0000");

        // Junk is simply not applied: the last colour that parsed stands,
        // so there is no invalid state to commit.
        s.on_key(k(KeyCode::Enter), &mut cfg);
        s.on_key(k(KeyCode::Tab), &mut cfg);
        type_str(&mut s, &mut cfg, "zz");
        assert_eq!(s.on_key(k(KeyCode::Enter), &mut cfg), Outcome::Apply);
        assert_eq!(cfg.appearance.border.to_string(), "#ff0000");
    }

    /// Every colour row in the config, as (section, label).
    fn colour_rows(cfg: &Config) -> Vec<(usize, &'static str)> {
        (0..SECTIONS.len())
            .flat_map(|sec| {
                fields(cfg, sec)
                    .into_iter()
                    .filter(|f| f.kind == Kind::Colour)
                    .map(move |f| (sec, f.label))
            })
            .collect()
    }

    #[test]
    fn enter_on_any_colour_row_opens_the_picker() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        let rows = colour_rows(&cfg);
        // border, border-focused, border-alert, bg, fg, accent.
        assert_eq!(rows.len(), 6, "{rows:?}");
        for (sec, label) in rows {
            goto(&mut s, &cfg, sec, label);
            s.on_key(k(KeyCode::Enter), &mut cfg);
            assert!(
                matches!(s.edit, Edit::Colour(_)),
                "{label} did not open the picker"
            );
            s.on_key(k(KeyCode::Esc), &mut cfg);
        }
    }

    #[test]
    fn the_picker_commits_on_enter_and_restores_on_escape() {
        for (sec, label) in colour_rows(&Config::default()) {
            let (mut s, mut cfg) = (Settings::new(), Config::default());
            goto(&mut s, &cfg, sec, label);
            let before = fields(&cfg, sec)[s.row].value.clone();

            // Escape: the live edits are undone, down to the original text.
            s.on_key(k(KeyCode::Enter), &mut cfg);
            s.on_key(k(KeyCode::Down), &mut cfg);
            s.on_key(k(KeyCode::Right), &mut cfg);
            assert_ne!(fields(&cfg, sec)[s.row].value, before, "{label} unchanged");
            assert_eq!(s.on_key(k(KeyCode::Esc), &mut cfg), Outcome::Apply);
            assert_eq!(
                fields(&cfg, sec)[s.row].value,
                before,
                "{label} not restored"
            );
            assert!(!s.editing());

            // Enter: the browsed colour stays.
            s.on_key(k(KeyCode::Enter), &mut cfg);
            s.on_key(k(KeyCode::Down), &mut cfg);
            s.on_key(k(KeyCode::Right), &mut cfg);
            let picked = fields(&cfg, sec)[s.row].value.clone();
            assert_eq!(s.on_key(k(KeyCode::Enter), &mut cfg), Outcome::Apply);
            assert_eq!(fields(&cfg, sec)[s.row].value, picked);
            assert!(!s.editing());
        }
    }

    #[test]
    fn hex_typed_into_the_picker_reaches_the_config() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        goto(&mut s, &cfg, 1, "border-focused");
        s.on_key(k(KeyCode::Enter), &mut cfg);
        s.on_key(k(KeyCode::Tab), &mut cfg);
        for _ in 0..8 {
            s.on_key(k(KeyCode::Backspace), &mut cfg);
        }
        type_str(&mut s, &mut cfg, "#ff8800");
        assert_eq!(s.on_key(k(KeyCode::Enter), &mut cfg), Outcome::Apply);
        assert_eq!(cfg.appearance.border_focused.to_string(), "#ff8800");
    }

    #[test]
    fn clicking_a_swatch_in_the_panel_sets_the_colour() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        let area = Rect::new(0, 0, 80, 30);
        let g = geometry(area);
        goto(&mut s, &cfg, 2, "accent");
        s.on_key(k(KeyCode::Enter), &mut cfg);
        let pr = picker_rect(g.fields);
        let out = s.on_mouse(click(pr.x + 7, pr.y + 8), area, &mut cfg);
        assert_eq!(out, Outcome::Apply);
        assert!(cfg.status.accent.to_string().starts_with('#'));
        // The click picks; enter is still what closes the picker.
        assert!(matches!(s.edit, Edit::Colour(_)));
    }

    #[test]
    fn the_picker_draws_inside_a_tiny_panel() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        goto(&mut s, &cfg, 1, "border");
        s.on_key(k(KeyCode::Enter), &mut cfg);
        for (w, h) in [(0u16, 0u16), (1, 1), (2, 2), (20, 6), (80, 30)] {
            let mut buf = Buffer::empty(TRect::new(0, 0, w.max(1), h.max(1)));
            s.draw(&mut buf, Rect::new(0, 0, w, h), &cfg);
        }
    }

    #[test]
    fn esc_cancels_a_text_edit() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        goto(&mut s, &cfg, 2, "time-format");
        s.on_key(k(KeyCode::Enter), &mut cfg);
        type_str(&mut s, &mut cfg, "xyz");
        assert_eq!(s.on_key(k(KeyCode::Esc), &mut cfg), Outcome::Continue);
        assert_eq!(cfg.status.time_format, "%H:%M");
        assert!(!s.editing());
    }

    #[test]
    fn list_field_splits_on_commas() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        goto(&mut s, &cfg, 2, "footer.left");
        s.on_key(k(KeyCode::Enter), &mut cfg);
        for _ in 0..40 {
            s.on_key(k(KeyCode::Backspace), &mut cfg);
        }
        type_str(&mut s, &mut cfg, "session, time,");
        assert_eq!(s.on_key(k(KeyCode::Enter), &mut cfg), Outcome::Apply);
        assert_eq!(
            cfg.status.footer.left,
            vec!["session".to_string(), "time".into()]
        );
    }

    #[test]
    fn leaving_a_list_field_as_it_was_does_not_split_it_again() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        let args = vec!["-c".to_string(), "echo a,b".into()];
        cfg.general.shell_args = args.clone();
        goto(&mut s, &cfg, 0, "shell-args");
        s.on_key(k(KeyCode::Enter), &mut cfg);
        s.on_key(k(KeyCode::Enter), &mut cfg);
        assert_eq!(cfg.general.shell_args, args);
    }

    #[test]
    fn header_and_footer_toggle_independently() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        assert!(!cfg.status.header.enabled);
        assert!(cfg.status.footer.enabled);

        goto(&mut s, &cfg, 2, "header.enabled");
        assert_eq!(s.on_key(k(KeyCode::Char(' ')), &mut cfg), Outcome::Apply);
        assert!(cfg.status.header.enabled);
        assert!(cfg.status.footer.enabled, "both rows can be on at once");

        goto(&mut s, &cfg, 2, "footer.enabled");
        assert_eq!(s.on_key(k(KeyCode::Char(' ')), &mut cfg), Outcome::Apply);
        assert!(!cfg.status.footer.enabled);
        assert!(cfg.status.header.enabled);
    }

    #[test]
    fn editing_a_header_list_leaves_the_footer_alone() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        let footer = cfg.status.footer.clone();
        goto(&mut s, &cfg, 2, "header.center");
        s.on_key(k(KeyCode::Enter), &mut cfg);
        for _ in 0..40 {
            s.on_key(k(KeyCode::Backspace), &mut cfg);
        }
        type_str(&mut s, &mut cfg, "time");
        assert_eq!(s.on_key(k(KeyCode::Enter), &mut cfg), Outcome::Apply);
        assert_eq!(cfg.status.header.center, vec!["time".to_string()]);
        assert_eq!(cfg.status.footer, footer);
    }

    #[test]
    fn effect_cycles_through_all_three() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        goto(&mut s, &cfg, 2, "effect");
        for want in [BarEffect::Starfield, BarEffect::Gradient, BarEffect::Flat] {
            s.on_key(c('+'), &mut cfg);
            assert_eq!(cfg.status.effect, want);
        }
        s.on_key(c('-'), &mut cfg);
        assert_eq!(cfg.status.effect, BarEffect::Gradient);
    }

    #[test]
    fn keys_preset_cycles_and_relists_the_keymap() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        goto(&mut s, &cfg, 0, "keys-preset");
        for (want, leader) in [
            (KeysPreset::Tmux, "ctrl+b "),
            (KeysPreset::Screen, "ctrl+a "),
            (KeysPreset::Vim, "ctrl+t "),
        ] {
            assert_eq!(s.on_key(c('+'), &mut cfg), Outcome::Apply);
            assert_eq!(cfg.general.keys_preset, want);
            let rows = fields(&cfg, KEYS);
            assert!(
                rows.iter().any(|f| f.value.starts_with(leader)),
                "{want:?} keymap has no {leader} bindings"
            );
        }
    }

    #[test]
    fn mouse_and_every_border_style_are_settable() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        goto(&mut s, &cfg, 1, "border-style");
        for name in BORDER_STYLES {
            assert_eq!(s.apply(&mut cfg, name), Outcome::Apply);
            assert_eq!(border_style_name(cfg.appearance.border_style), *name);
        }
        // `none` is a real choice, not an error state: a borderless layout
        // has to be reachable without editing TOML.
        assert_eq!(cfg.appearance.border_style, BorderStyle::None);

        goto(&mut s, &cfg, 0, "mouse");
        s.on_key(k(KeyCode::Char(' ')), &mut cfg);
        assert!(!cfg.general.mouse);
        s.on_key(k(KeyCode::Char(' ')), &mut cfg);
        assert!(cfg.general.mouse);
    }

    #[test]
    fn key_capture_rebinds_and_unbinds_the_old_key() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        s.section = KEYS;
        s.focus = Focus::Fields;
        s.row = krow(&cfg, "alt+left");
        let action = fields(&cfg, KEYS)[s.row]
            .value
            .split_once('→')
            .map(|(_, a)| a.trim().to_string())
            .unwrap();

        s.on_key(k(KeyCode::Enter), &mut cfg);
        let out = s.on_key(KeyEvent::new(KeyCode::F(9), KeyModifiers::NONE), &mut cfg);
        assert_eq!(out, Outcome::Apply);
        assert_eq!(key_row(&cfg, "alt+left"), None);
        assert_eq!(cfg.keys["alt+left"], "none");
        assert_eq!(cfg.keys["f9"], action);
    }

    /// One press is one chord. Taken for the whole binding, a bare letter
    /// would be the action's from then on and never reach a pane again.
    #[test]
    fn key_capture_keeps_the_prefix_of_a_prefixed_binding() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        cfg.keys.insert("ctrl+t f9".into(), "detach".into());
        s.section = KEYS;
        s.focus = Focus::Fields;
        s.row = krow(&cfg, "ctrl+t f9");
        s.on_key(k(KeyCode::Enter), &mut cfg);
        s.on_key(k(KeyCode::F(10)), &mut cfg);
        assert_eq!(key_row(&cfg, "f10"), None, "{:?}", cfg.keys);
        assert_eq!(key_row(&cfg, "ctrl+t f9"), None);
        assert_eq!(cfg.keys["ctrl+t f10"], "detach");
        assert_eq!(s.row, krow(&cfg, "ctrl+t f10"), "lost the row");
    }

    #[test]
    fn key_capture_refuses_to_shadow() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        let before = cfg.keys.clone();
        s.section = KEYS;
        s.focus = Focus::Fields;
        s.row = krow(&cfg, "alt+left");
        s.on_key(k(KeyCode::Enter), &mut cfg);
        let out = s.on_key(KeyEvent::new(KeyCode::Right, KeyModifiers::ALT), &mut cfg);
        assert_eq!(out, Outcome::Continue);
        assert!(s.error.is_some());
        assert_eq!(cfg.keys, before);
    }

    #[test]
    fn d_unbinds_instead_of_dropping_the_override() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        s.section = KEYS;
        s.focus = Focus::Fields;
        s.row = krow(&cfg, "alt+left");
        let n = fields(&cfg, KEYS).len();
        assert_eq!(s.on_key(c('d'), &mut cfg), Outcome::Apply);
        // Removing the override would restore the preset binding, so the
        // unbind has to be recorded as an explicit "none".
        assert_eq!(cfg.keys["alt+left"], "none");
        assert_eq!(key_row(&cfg, "alt+left"), None);
        assert_eq!(fields(&cfg, KEYS).len(), n - 1);
    }

    /// The config takes more than one spelling of a key, and the panel writes
    /// only one of them.
    #[test]
    fn a_binding_spelled_another_way_in_the_config_can_still_be_changed() {
        let written = || {
            let mut cfg = Config::default();
            cfg.keys.insert("option+f9".into(), "detach".into());
            cfg
        };
        let (mut s, mut cfg) = (Settings::new(), written());
        s.section = KEYS;
        s.focus = Focus::Fields;
        s.row = krow(&cfg, "alt+f9");
        assert_eq!(s.on_key(c('d'), &mut cfg), Outcome::Apply);
        assert_eq!(key_row(&cfg, "alt+f9"), None, "still bound: {:?}", cfg.keys);

        let mut cfg = written();
        let row = krow(&cfg, "alt+f9");
        set(&mut cfg, KEYS, row, "alt+f9 → quit").unwrap();
        let (map, _) = cfg.keymap();
        assert_eq!(map[&"alt+f9".parse().unwrap()], Action::Quit);

        // Unbound under the other spelling, then added again.
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        cfg.keys.insert("option+f9".into(), "none".into());
        s.section = KEYS;
        s.on_key(c('a'), &mut cfg);
        s.on_key(KeyEvent::new(KeyCode::F(9), KeyModifiers::ALT), &mut cfg);
        type_str(&mut s, &mut cfg, "quit");
        s.on_key(k(KeyCode::Enter), &mut cfg);
        assert!(key_row(&cfg, "alt+f9").is_some(), "{:?}", cfg.keys);
    }

    #[test]
    fn overrides_are_marked_in_the_listing() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        let (w, h) = (80u16, 40u16);
        s.section = KEYS;
        s.focus = Focus::Fields;
        s.row = krow(&cfg, "alt+left");
        let mut buf = Buffer::empty(TRect::new(0, 0, w, h));
        s.draw(&mut buf, Rect::new(0, 0, w, h), &cfg);
        assert!(!text_of(&buf, w, h).contains("*alt+left"));

        cfg.keys.insert("alt+left".into(), "quit".into());
        s.row = krow(&cfg, "alt+left");
        s.draw(&mut buf, Rect::new(0, 0, w, h), &cfg);
        assert!(text_of(&buf, w, h).contains("*alt+left"));
    }

    #[test]
    fn a_adds_a_binding_through_the_action_picker() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        s.section = KEYS;
        s.on_key(c('a'), &mut cfg);
        s.on_key(KeyEvent::new(KeyCode::F(12), KeyModifiers::NONE), &mut cfg);
        type_str(&mut s, &mut cfg, "quit");
        assert_eq!(s.on_key(k(KeyCode::Enter), &mut cfg), Outcome::Apply);
        assert_eq!(cfg.keys["f12"], "quit");
        assert!(!s.editing());
    }

    #[test]
    fn the_action_picker_scrolls_to_the_selected_action() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        let (w, h) = (80u16, 20u16);
        s.section = KEYS;
        s.on_key(c('a'), &mut cfg);
        s.on_key(KeyEvent::new(KeyCode::F(12), KeyModifiers::NONE), &mut cfg);
        let last = ALL_ACTIONS.last().unwrap().to_string();
        for _ in ALL_ACTIONS {
            s.on_key(k(KeyCode::Down), &mut cfg);
        }
        let mut buf = Buffer::empty(TRect::new(0, 0, w, h));
        s.draw(&mut buf, Rect::new(0, 0, w, h), &cfg);
        assert!(text_of(&buf, w, h).contains(&last), "{last} is not drawn");
    }

    #[test]
    fn s_asks_for_a_save_and_esc_closes() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        assert_eq!(s.on_key(c('s'), &mut cfg), Outcome::Save);
        assert_eq!(s.on_key(k(KeyCode::Esc), &mut cfg), Outcome::Close);
    }

    #[test]
    fn a_save_says_so_until_the_next_key() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        s.saved(Ok("saved ~/x.toml".into()));
        assert_eq!(s.notice.as_deref(), Some("saved ~/x.toml"));
        s.on_key(k(KeyCode::Down), &mut cfg);
        assert_eq!(s.notice, None);
        s.saved(Err("save failed: denied".into()));
        assert_eq!(s.error.as_deref(), Some("save failed: denied"));
    }

    #[test]
    fn d_does_nothing_while_the_sections_have_the_focus() {
        for (section, row) in [(KEYS, 0), (OPEN, 1)] {
            let (mut s, mut cfg) = (Settings::new(), Config::default());
            (s.section, s.row) = (section, row);
            assert_eq!(s.on_key(c('d'), &mut cfg), Outcome::Continue);
            assert_eq!(cfg, Config::default(), "section {section}");
        }
    }

    #[test]
    fn busy_spinner_cycles_from_the_agents_section() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        goto(&mut s, &cfg, 3, "busy-spinner");
        for want in [
            BusySpinner::Circle,
            BusySpinner::Line,
            BusySpinner::Dots,
            BusySpinner::None,
            BusySpinner::Braille,
        ] {
            assert_eq!(s.on_key(c('+'), &mut cfg), Outcome::Apply);
            assert_eq!(cfg.agents.busy_spinner, want);
        }
    }

    #[test]
    fn title_position_cycles_through_all_three() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        goto(&mut s, &cfg, 1, "title-position");
        for want in [
            TitlePosition::Bottom,
            TitlePosition::Hidden,
            TitlePosition::Top,
        ] {
            assert_eq!(s.on_key(c('+'), &mut cfg), Outcome::Apply);
            assert_eq!(cfg.appearance.title_position, want);
        }
    }

    #[test]
    fn image_passthrough_toggles_from_the_general_section() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        goto(&mut s, &cfg, 0, "passthrough-images");
        assert!(cfg.general.passthrough_images);
        assert_eq!(s.on_key(k(KeyCode::Char(' ')), &mut cfg), Outcome::Apply);
        assert!(!cfg.general.passthrough_images);
    }

    /// Every leaf key of a serialized `Config`, as `table.field` paths.
    fn leaf_keys(v: &toml::Value, prefix: &str, out: &mut Vec<String>) {
        match v {
            toml::Value::Table(t) => {
                for (k, v) in t {
                    let p = if prefix.is_empty() {
                        k.clone()
                    } else {
                        format!("{prefix}.{k}")
                    };
                    leaf_keys(v, &p, out);
                }
            }
            _ => out.push(prefix.to_string()),
        }
    }

    // "Fully customizable within the UI" is a promise, not an aspiration: a
    // field added to `Config` without a row here is unreachable without
    // hand-editing the TOML.
    #[test]
    fn every_config_key_has_a_row() {
        let cfg = Config::default();
        let top = toml::Value::try_from(&cfg).unwrap();
        for (section, table) in ["general", "appearance", "status", "agents", "open"]
            .iter()
            .enumerate()
        {
            let mut keys = vec![];
            leaf_keys(&top[table], "", &mut keys);
            let labels: Vec<&str> = fields(&cfg, section).iter().map(|f| f.label).collect();
            // Each open command is a row of its own, not a labelled one.
            for key in keys.iter().filter(|k| !k.starts_with("commands.")) {
                assert!(labels.contains(&key.as_str()), "[{table}] {key} has no row");
            }
        }
    }

    // Unbinding everything leaves the keys section with no rows at all; every
    // key and click must still be a no-op rather than an index panic.
    #[test]
    fn an_empty_keys_section_survives_input() {
        let mut cfg = Config::default();
        for b in cfg
            .keymap()
            .0
            .keys()
            .map(|b| b.to_string())
            .collect::<Vec<_>>()
        {
            cfg.keys.insert(b, "none".into());
        }
        assert!(fields(&cfg, KEYS).is_empty());

        let mut s = Settings::new();
        s.section = KEYS;
        s.focus = Focus::Fields;
        let area = Rect::new(0, 0, 60, 20);
        for ev in [
            k(KeyCode::Down),
            k(KeyCode::Up),
            k(KeyCode::Right),
            k(KeyCode::Left),
            k(KeyCode::Enter),
            c('d'),
        ] {
            assert_eq!(s.on_key(ev, &mut cfg), Outcome::Continue);
        }
        s.on_mouse(click(30, 5), area, &mut cfg);
        let mut buf = Buffer::empty(TRect::new(0, 0, 60, 20));
        s.draw(&mut buf, area, &cfg);
    }

    // A config read off disk can hold values the UI's own ranges forbid.
    // Listing and drawing them must report, not panic.
    #[test]
    fn out_of_range_values_from_toml_draw_without_panicking() {
        let cfg: Config = toml::from_str(
            r#"
            [general]
            scrollback = 99999999
            prefix-timeout-ms = 18446744073709551615
            [appearance]
            gap = 65535
            [status]
            separator = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            [keys]
            "not a key" = "quit"
            "ctrl+t z" = "not an action"
            "#,
        )
        .unwrap();
        let mut s = Settings::new();
        let mut buf = Buffer::empty(TRect::new(0, 0, 20, 6));
        for section in 0..SECTIONS.len() {
            s.section = section;
            s.draw(&mut buf, Rect::new(0, 0, 20, 6), &cfg);
        }
    }

    #[test]
    fn every_field_round_trips_through_the_setter() {
        for section in 0..SECTIONS.len() {
            let mut cfg = Config::default();
            let before = cfg.clone();
            for (i, f) in fields(&before, section).iter().enumerate() {
                set(&mut cfg, section, i, &f.value)
                    .unwrap_or_else(|e| panic!("{section}:{i} {}: {e}", f.label));
            }
            assert_eq!(cfg, before, "section {section} drifted");
        }
    }

    #[test]
    fn left_and_esc_lead_back_from_every_kind_of_row() {
        for section in 0..SECTIONS.len() {
            for row in 0..fields(&Config::default(), section).len() {
                for back in [KeyCode::Left, KeyCode::Esc] {
                    let (mut s, mut cfg) = (Settings::new(), Config::default());
                    (s.section, s.row, s.focus) = (section, row, Focus::Fields);
                    assert_eq!(s.on_key(k(back), &mut cfg), Outcome::Continue);
                    assert_eq!(s.focus, Focus::Sections, "{section}:{row}");
                    assert_eq!(cfg, Config::default(), "{section}:{row}");
                }
            }
        }
    }

    #[test]
    fn open_commands_are_extensions_and_a_picked_program() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        (s.section, s.focus) = (OPEN, Focus::Fields);
        let cmds = |cfg: &Config| {
            cfg.open
                .commands
                .iter()
                .map(|(p, c)| format!("{p}={c}"))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            cmds(&cfg),
            ["default=less -+F {}"],
            "a default to start from"
        );

        // Extensions as typed, then a program from the list.
        s.on_key(c('a'), &mut cfg);
        type_str(&mut s, &mut cfg, "md, markdown");
        s.on_key(k(KeyCode::Enter), &mut cfg);
        assert!(matches!(&s.edit, Edit::PickOpen { pattern: Some(p), .. } if p == ".md,.markdown"));
        type_str(&mut s, &mut cfg, "less");
        assert_eq!(s.on_key(k(KeyCode::Enter), &mut cfg), Outcome::Apply);
        assert_eq!(
            cmds(&cfg),
            [".md,.markdown=less -+F {}", "default=less -+F {}"]
        );
        assert_eq!(s.row, 1, "on the row just added");

        // A command not in the list is taken as typed.
        s.on_key(c('a'), &mut cfg);
        type_str(&mut s, &mut cfg, ".sql");
        s.on_key(k(KeyCode::Enter), &mut cfg);
        type_str(&mut s, &mut cfg, "pspg {}");
        s.on_key(k(KeyCode::Enter), &mut cfg);
        assert_eq!(cfg.open.commands[".sql"], "pspg {}");

        // Enter on a row picks a new command for it, the current one first.
        s.row = 3;
        s.on_key(k(KeyCode::Enter), &mut cfg);
        assert!(matches!(&s.edit, Edit::PickOpen { cmds, .. } if cmds[0] == "less -+F {}"));
        type_str(&mut s, &mut cfg, "cat {}; read _");
        s.on_key(k(KeyCode::Enter), &mut cfg);
        assert_eq!(cfg.open.commands["default"], "cat {}; read _");

        // `d` deletes, and never the placement or the add row.
        s.row = 1;
        assert_eq!(s.on_key(c('d'), &mut cfg), Outcome::Apply);
        assert_eq!(cmds(&cfg), [".sql=pspg {}", "default=cat {}; read _"]);
        for row in [0, 3] {
            s.row = row;
            s.on_key(c('d'), &mut cfg);
        }
        assert_eq!(cfg.open.commands.len(), 2);
    }

    #[test]
    fn the_programs_for_an_extension_come_first() {
        assert_eq!(viewers_for(".md", Some("mine {}"))[0], "mine {}");
        let any = viewers_for("default", None);
        assert!(any.contains(&open::FALLBACK.to_string()));
        assert!(!any.iter().any(|c| c.starts_with("jq ")), "{any:?}");
    }

    #[test]
    fn moving_off_a_text_edit_keeps_it() {
        for code in [KeyCode::Tab, KeyCode::Up, KeyCode::Down] {
            let (mut s, mut cfg) = (Settings::new(), Config::default());
            goto(&mut s, &cfg, 2, "time-format");
            s.on_key(k(KeyCode::Enter), &mut cfg);
            type_str(&mut s, &mut cfg, "!");
            assert_eq!(s.on_key(k(code), &mut cfg), Outcome::Apply);
            assert_eq!(cfg.status.time_format, "%H:%M!");
            assert!(!s.editing());
        }
    }

    #[test]
    fn navigation_moves_rows_and_switches_focus() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        s.focus = Focus::Fields;
        s.on_key(c('j'), &mut cfg);
        assert_eq!(s.row, 1);
        s.on_key(c('k'), &mut cfg);
        assert_eq!(s.row, 0);
        s.on_key(k(KeyCode::Tab), &mut cfg);
        assert_eq!(s.focus, Focus::Sections);
        s.on_key(k(KeyCode::Down), &mut cfg);
        assert_eq!(s.section, 1);
        s.on_key(k(KeyCode::Right), &mut cfg);
        assert_eq!(s.focus, Focus::Fields);
        // Off the ends is a no-op, not a panic.
        s.on_key(k(KeyCode::Up), &mut cfg);
        assert_eq!(s.row, 0);
    }

    #[test]
    fn mouse_selects_sections_and_rows() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        let area = Rect::new(0, 0, 80, 24);
        let g = geometry(area);

        s.on_mouse(click(g.sections.x + 1, g.sections.y + 2), area, &mut cfg);
        assert_eq!(s.section, 2);

        s.on_mouse(click(g.fields.x + 3, g.fields.y + 3), area, &mut cfg);
        assert_eq!(s.row, 3);
        assert_eq!(fields(&cfg, 2)[s.row].label, "header.right");
    }

    #[test]
    fn clicking_a_bool_row_toggles_it() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        let area = Rect::new(0, 0, 80, 24);
        let g = geometry(area);
        let i = fields(&cfg, 0)
            .iter()
            .position(|f| f.label == "mouse")
            .unwrap();
        let out = s.on_mouse(click(g.fields.x + 1, g.fields.y + i as u16), area, &mut cfg);
        assert_eq!(out, Outcome::Apply);
        assert!(!cfg.general.mouse);
    }

    #[test]
    fn wheel_scrolls_the_field_list() {
        let (mut s, mut cfg) = (Settings::new(), Config::default());
        let area = Rect::new(0, 0, 40, 8);
        s.section = KEYS;
        let wheel = MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 20,
            row: 3,
            modifiers: KeyModifiers::NONE,
        };
        s.on_mouse(wheel, area, &mut cfg);
        assert_eq!(s.scroll, 1);
        let g = geometry(area);
        let (rows, total) = (g.fields.h as usize, fields(&cfg, KEYS).len());
        // Row 0 is still selected, so the view snaps back to keep it visible.
        assert_eq!(s.eff_scroll(rows, total), 0);
        s.row = 10;
        assert_eq!(s.eff_scroll(rows, total), 11 - rows);
    }

    #[test]
    fn draw_survives_a_tiny_area() {
        let cfg = Config::default();
        let mut s = Settings::new();
        s.section = KEYS;
        s.row = 20;
        let mut buf = Buffer::empty(TRect::new(0, 0, 10, 5));
        s.draw(&mut buf, Rect::new(0, 0, 10, 5), &cfg);
        // Also: a panel larger than the buffer must clip, not panic.
        s.draw(&mut buf, Rect::new(2, 2, 40, 40), &cfg);
    }

    #[test]
    fn draw_renders_the_section_names() {
        let cfg = Config::default();
        let s = Settings::new();
        let mut buf = Buffer::empty(TRect::new(0, 0, 80, 24));
        s.draw(&mut buf, Rect::new(0, 0, 80, 24), &cfg);
        let text = text_of(&buf, 80, 24);
        for name in SECTIONS {
            assert!(text.contains(name), "missing {name}\n{text}");
        }
        assert!(text.contains("scrollback"));
        assert!(text.contains("Esc to close"));
    }

    #[test]
    fn colours_get_a_swatch_and_switches_a_dot() {
        let cfg = Config::default();
        let mut s = Settings::new();
        s.section = 1;
        let mut buf = Buffer::empty(TRect::new(0, 0, 90, 22));
        s.draw(&mut buf, Rect::new(0, 0, 90, 22), &cfg);
        let text = text_of(&buf, 90, 22);
        let hex = cfg.appearance.border_focused.to_string();
        assert!(text.contains(&format!("██ {hex}")), "{text}");
        assert!(text.contains("● on") && text.contains("○ off"), "{text}");
        let swatch = buf
            .content()
            .iter()
            .filter(|c| c.symbol() == "█")
            .map(|c| c.fg)
            .collect::<Vec<_>>();
        assert!(swatch.contains(&cfg.appearance.border_focused.into()));
    }

    #[test]
    fn about_shows_the_version_and_the_url_and_edits_nothing() {
        let mut cfg = Config::default();
        let mut s = Settings::new();
        s.section = ABOUT;
        let mut buf = Buffer::empty(TRect::new(0, 0, 80, 24));
        s.draw(&mut buf, Rect::new(0, 0, 80, 24), &cfg);
        let text = text_of(&buf, 80, 24);
        assert!(text.contains(env!("CARGO_PKG_VERSION")), "{text}");
        assert!(text.contains("github.com/statico/ttmux"), "{text}");

        let before = cfg.clone();
        for code in [
            KeyCode::Right,
            KeyCode::Enter,
            KeyCode::Down,
            KeyCode::Left,
            KeyCode::Enter,
        ] {
            s.on_key(k(code), &mut cfg);
        }
        assert_eq!(cfg, before);
    }
}
