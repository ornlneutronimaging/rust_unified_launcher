//! Unified launcher for all neutron imaging entry points (Rust GUIs, Jupyter
//! portals, marimo portals, Python applications).
//!
//! Everything the launcher shows comes from `applications.toml` next to this
//! repository — adding, removing or editing an application never requires a
//! recompile. Each entry is a plain argv command (usually one of the existing
//! `menu/start_*` or repo `launch_*.sh` scripts), so the launch logic itself
//! stays where it always was.
//!
//! Keyboard driven: the search bar is focused at startup, ↑/↓ move the
//! selection through the filtered list, Enter launches it, Esc clears the
//! search (and closes the launcher when the search is already empty).
//!
//! Under the filter sits the "Ask" box (`ask` module): type what you want
//! to do in plain words and the best-matching applications are listed
//! right under it, with the words that matched. Ranked keyword search with
//! synonyms and per-app example questions — no language model.

mod ask;
mod feedback;
mod theme;
mod tutorial;
mod tutorial_button;
mod zoom;

use eframe::egui;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;

const DEFAULT_CONFIG: &str =
    "/SNS/VENUS/shared/software/git/rust_unified_launcher/applications.toml";
const LOGO_BYTES: &[u8] = include_bytes!("../logos/ImagingLogo.png");
const LOGO_MAX_HEIGHT: f32 = 56.0;
const PREVIEW_PANEL_WIDTH: f32 = 340.0;
const CATEGORY_PANEL_WIDTH: f32 = 210.0;
/// Seconds during which an app's Launch button stays disabled after a click.
const LAUNCH_COOLDOWN: f64 = 5.0;
/// Seconds after a launch during which a non-zero exit is reported as a
/// failure in the status bar (later exits are reaped silently).
const FAILURE_WINDOW: f64 = 15.0;
/// Script listing this user's Firefox/Chrome/Jupyter processes across the
/// shared analysis machines. The browser profile lives on shared NFS/GPFS
/// storage, so a browser running on ANY analysis node locks it and makes new
/// launches on this machine fail with "already running". Run in `list` mode
/// when a browser launch fails, to show WHERE the other browser is running.
/// It works over passwordless SSH, which the script sets up itself for users
/// who have no SSH key yet. (The "Fix browser issue" button no longer uses
/// the script's `kill` mode: it just resets the profile, see
/// `reset_firefox_profile`.)
const BROWSER_SCAN_SCRIPT: &str =
    "/SNS/VENUS/shared/software/bin/list_and_fix_running_browser.sh";
/// Number of `~/.mozilla.bak-<timestamp>` backups kept by "Fix browser issue".
const MOZILLA_BACKUPS_KEPT: usize = 3;
/// Seconds between checks of the config file's mtime (auto-reload).
const CONFIG_CHECK_PERIOD: f64 = 1.0;
/// Seconds between re-checks of every app's `check_path` availability.
const AVAILABILITY_PERIOD: f64 = 5.0;
/// Number of entries shown in the "Recently used" section.
const RECENT_SHOWN: usize = 5;
/// Number of suggestions listed under the Ask box.
const ASK_SHOWN: usize = 5;

/// Pseudo category id of the sidebar's "Favorites" view (the apps the user
/// starred). Not a valid `[[category]]` id, so it can never collide.
const FAVORITES_VIEW: &str = "\u{2605}favorites";

// ---------------------------------------------------------------------------
// Configuration (applications.toml)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct Config {
    #[serde(default = "default_title")]
    title: String,
    #[serde(default = "default_subtitle")]
    subtitle: String,
    #[serde(default, rename = "category")]
    categories: Vec<Category>,
    #[serde(default, rename = "app")]
    apps: Vec<AppEntry>,
    /// Directory of the shared usage database. Every successful launch
    /// appends one JSON line to `<usage_db>/records/<user>.jsonl` (user, local
    /// date/time, application, category, host). Omit to disable recording.
    #[serde(default)]
    usage_db: Option<String>,
    /// Environments inspected by the "Show library versions" switch offered
    /// in an unlocked password-protected category (see `LibraryVersions`).
    #[serde(default)]
    library_versions: LibraryVersions,
    /// `[ask]`: tuning of the Ask box (see the `ask` module).
    #[serde(default)]
    ask: AskConfig,
    /// `[[notice]]`: announcements shown under the header until the user
    /// dismisses them (per user) or their `until` date has passed.
    #[serde(default, rename = "notice")]
    notices: Vec<Notice>,
    /// `[[instrument]]`: the beamlines offered by the instrument selector of
    /// the header. None declared: no selector, every app is shown.
    #[serde(default, rename = "instrument")]
    instruments: Vec<Instrument>,
    /// Id of the instrument the apps were restricted to when the config was
    /// loaded (see `restrict_to_instrument`); never read from the file.
    #[serde(skip)]
    active_instrument: Option<String>,
    /// Problems found by `validate_config` on the whole file, before the
    /// apps of the other instruments were dropped; never read from the file.
    #[serde(skip)]
    warnings: Vec<String>,
}

/// A beamline of the header's instrument selector (`[[instrument]]`).
/// Selecting one keeps the apps that list its id in their `instruments`
/// plus the apps that list none (the tools common to every instrument); the
/// other apps do not exist until the selection changes.
#[derive(Deserialize)]
struct Instrument {
    id: String,
    name: String,
    /// Host-name prefixes (case-insensitive) of the machines where this
    /// instrument is the one selected when the launcher starts, e.g. `bl10`
    /// for the VENUS analysis machines.
    #[serde(default)]
    hosts: Vec<String>,
    /// Absolute path of a picture (PNG / JPEG) shown faded behind the
    /// categories, the list and the preview while this instrument is
    /// selected, as on the Setup screen of rust_normalization.
    #[serde(default)]
    backdrop: Option<String>,
    /// `cover` (default, also any other value): the picture is scaled to
    /// fill the area, its overflow cropped — for a photo. `corner`: the
    /// whole picture rises from the lower right corner — for a planet on a
    /// transparent background.
    #[serde(default)]
    backdrop_fit: String,
}

/// An announcement to every user — a renamed tool, a planned outage… Shown
/// as an ℹ (or ⚠ when `warning`) banner under the header until "Got it" is
/// pressed, which hides it for that user only (see `DismissedFile`); `until`
/// (`YYYY-MM-DD`) hides it for everyone after that day.
#[derive(Deserialize, Clone)]
struct Notice {
    /// Stable key of the dismissal: change it to show an edited notice again
    /// to those who dismissed the previous text.
    id: String,
    text: String,
    #[serde(default)]
    until: Option<String>,
    #[serde(default)]
    warning: bool,
}

impl Notice {
    /// Still to be shown on `today` (`YYYY-MM-DD`; the ISO form compares as
    /// text). A malformed `until` never hides a notice.
    fn active_on(&self, today: &str) -> bool {
        match &self.until {
            Some(until) if until.len() == 10 && today.len() == 10 => today <= until.as_str(),
            _ => true,
        }
    }
}

/// `[ask]`: groups of words the Ask box treats as equivalent, e.g.
/// `["tiff", "tif", "image", "images"]`. A question word hits an entry
/// through any word of its group (scoring one point less than a direct hit).
#[derive(Deserialize, Default)]
struct AskConfig {
    #[serde(default)]
    synonyms: Vec<Vec<String>>,
    /// Name of the application that turns a description into a whole
    /// workflow (the Tool Advisor). When it names an entry the user can
    /// see, the Ask row ends with a button that launches it — with
    /// `--ask <the question typed>` when there is one — and the suggestions
    /// offer it too. Unset (or unknown name): no button.
    #[serde(default)]
    advisor: Option<String>,
    /// Text of that button.
    #[serde(default = "default_advisor_label")]
    advisor_label: String,
}

fn default_advisor_label() -> String {
    "💡 Guide me".to_owned()
}

fn default_title() -> String {
    "Neutron Imaging Launcher".to_owned()
}

fn default_subtitle() -> String {
    "Select the application you want to launch".to_owned()
}

#[derive(Deserialize)]
struct Category {
    id: String,
    name: String,
    /// Non-empty: the category is locked until one of these passwords is
    /// typed (case-insensitive). While locked its apps are hidden from the
    /// All view, the search results and "Recently used".
    #[serde(default)]
    passwords: Vec<String>,
    /// Non-empty: the category exists only for these login names (compared
    /// case-insensitively with `$USER`). For anyone else it is dropped at
    /// load time together with its apps, so it never shows up anywhere —
    /// sidebar, All view, search, Ask box, favorites, "Recently used".
    #[serde(default)]
    users: Vec<String>,
}

impl Config {
    /// Drop the categories reserved for other users (`users = [...]`), and
    /// the apps that belong to them.
    fn restrict_to_user(&mut self, user: &str) {
        let hidden: Vec<String> = self
            .categories
            .iter()
            .filter(|c| !c.users.is_empty() && !c.users.iter().any(|u| u.eq_ignore_ascii_case(user)))
            .map(|c| c.id.clone())
            .collect();
        if hidden.is_empty() {
            return;
        }
        self.categories.retain(|c| !hidden.contains(&c.id));
        self.apps.retain(|a| !hidden.contains(&a.category));
    }

    /// The instrument to show: the one clicked in the selector this session
    /// (`chosen`) when it still exists, else the one whose `hosts` match
    /// this machine, else the first declared. `None` when the config
    /// declares no instrument.
    fn pick_instrument(&self, chosen: Option<&str>, host: &str) -> Option<String> {
        let host = host.to_lowercase();
        chosen
            .and_then(|s| self.instruments.iter().find(|i| i.id.eq_ignore_ascii_case(s)))
            .or_else(|| {
                self.instruments.iter().find(|i| {
                    i.hosts
                        .iter()
                        .any(|h| !h.is_empty() && host.starts_with(&h.to_lowercase()))
                })
            })
            .or_else(|| self.instruments.first())
            .map(|i| i.id.clone())
    }

    /// Keep the apps of instrument `id` (those listing it in `instruments`,
    /// and those listing nothing) and drop the others, so they never show
    /// up anywhere — list, search, Ask box, favorites, "Recently used".
    fn restrict_to_instrument(&mut self, id: &str) {
        self.apps.retain(|a| {
            a.instruments.is_empty() || a.instruments.iter().any(|i| i.eq_ignore_ascii_case(id))
        });
        self.active_instrument = Some(id.to_owned());
    }
}

#[cfg(test)]
mod user_categories_tests {
    use super::*;

    const TOML: &str = r#"
[[category]]
id = "rust"
name = "Rust"
[[category]]
id = "cis"
name = "CIS"
users = ["j35"]
[[app]]
name = "Viewer"
category = "rust"
command = ["/bin/true"]
[[app]]
name = "Usage Monitor"
category = "cis"
command = ["/bin/true"]
"#;

    #[test]
    fn a_users_category_is_kept_for_its_users_only() {
        let mut cfg: Config = toml::from_str(TOML).unwrap();
        cfg.restrict_to_user("J35");
        assert_eq!(cfg.categories.len(), 2);
        assert_eq!(cfg.apps.len(), 2);

        let mut cfg: Config = toml::from_str(TOML).unwrap();
        cfg.restrict_to_user("someone");
        assert_eq!(cfg.categories.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["rust"]);
        assert_eq!(cfg.apps.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), ["Viewer"]);
    }
}

#[cfg(test)]
mod instrument_tests {
    use super::*;

    const TOML: &str = r#"
[[instrument]]
id = "venus"
name = "VENUS"
hosts = ["bl10"]
[[instrument]]
id = "mars"
name = "MARS"
hosts = ["cg1d"]
[[category]]
id = "rust"
name = "Rust"
[[app]]
name = "Viewer"
category = "rust"
command = ["/bin/true"]
[[app]]
name = "TOF Profile"
category = "rust"
instruments = ["venus"]
command = ["/bin/true"]
[[app]]
name = "Sample Catalog"
category = "rust"
instruments = ["MARS"]
command = ["/bin/true"]
[[app]]
name = "Typo"
category = "rust"
instruments = ["venous"]
command = ["/bin/true"]
"#;

    fn names(cfg: &Config) -> Vec<&str> {
        cfg.apps.iter().map(|a| a.name.as_str()).collect()
    }

    #[test]
    fn an_instrument_keeps_its_apps_and_the_common_ones() {
        let mut cfg: Config = toml::from_str(TOML).unwrap();
        cfg.restrict_to_instrument("venus");
        assert_eq!(names(&cfg), ["Viewer", "TOF Profile"]);
        assert_eq!(cfg.active_instrument.as_deref(), Some("venus"));

        let mut cfg: Config = toml::from_str(TOML).unwrap();
        cfg.restrict_to_instrument("mars");
        assert_eq!(names(&cfg), ["Viewer", "Sample Catalog"]);
    }

    #[test]
    fn the_instrument_is_the_chosen_one_then_the_host_then_the_first() {
        let cfg: Config = toml::from_str(TOML).unwrap();
        let pick = |chosen, host| cfg.pick_instrument(chosen, host);
        assert_eq!(pick(Some("mars"), "bl10-analysis6.sns.gov").as_deref(), Some("mars"));
        assert_eq!(pick(None, "CG1D-analysis1.ornl.gov").as_deref(), Some("mars"));
        assert_eq!(pick(None, "bl10-analysis6.sns.gov").as_deref(), Some("venus"));
        assert_eq!(pick(None, "analysis-node21.sns.gov").as_deref(), Some("venus"));
        // A chosen instrument that is no longer declared falls back to the host.
        assert_eq!(pick(Some("gone"), "cg1d-analysis3.ornl.gov").as_deref(), Some("mars"));
    }

    #[test]
    fn no_instrument_declared_means_no_selection() {
        let cfg: Config = toml::from_str("[[app]]\nname = \"A\"\ncategory = \"c\"").unwrap();
        assert_eq!(cfg.pick_instrument(Some("venus"), "bl10-analysis6"), None);
    }

    #[test]
    fn an_unknown_instrument_id_is_reported() {
        let cfg: Config = toml::from_str(TOML).unwrap();
        let warnings = validate_config(&cfg);
        assert_eq!(warnings, ["\"Typo\" lists unknown instrument \"venous\""]);
    }
}

/// `[library_versions]`: the admin "Show library versions" switch. Lists,
/// for each configured Python environment (pixi, conda, venv…), the version
/// of its installed packages — to check e.g. which NeuNorm the marimo
/// notebooks use versus the Jupyter ones.
#[derive(Deserialize, Clone, Default)]
struct LibraryVersions {
    /// Packages listed first in every environment, in this order, with
    /// "not installed" when missing (names compared case-insensitively,
    /// `-`, `_` and `.` treated alike). The other installed packages are
    /// behind the "All packages" section and the filter box.
    #[serde(default)]
    packages: Vec<String>,
    #[serde(default, rename = "environment")]
    environments: Vec<EnvEntry>,
}

#[derive(Deserialize, Clone)]
struct EnvEntry {
    name: String,
    /// The environment's `python` executable.
    python: String,
}

#[derive(Deserialize)]
struct AppEntry {
    name: String,
    #[serde(default)]
    description: String,
    category: String,
    /// Optional sub-section shown as a smaller header inside the category.
    /// Apps sharing a section must be consecutive in the file — the header is
    /// emitted whenever the section of the listed apps changes.
    #[serde(default)]
    section: Option<String>,
    /// Ids of the `[[instrument]]`s this app is for; it is hidden while
    /// another instrument is selected in the header. Empty: a tool common
    /// to every instrument, always shown.
    #[serde(default)]
    instruments: Vec<String>,
    /// Argv of the process to spawn (first element is the executable).
    /// May be omitted when `url` is set.
    #[serde(default)]
    command: Vec<String>,
    /// Web page opened in the default browser instead of running `command`.
    #[serde(default)]
    url: Option<String>,
    /// Working directory for the spawned process; defaults to the directory
    /// of the checked path (see `check_path`).
    #[serde(default)]
    workdir: Option<String>,
    /// Absolute path of a screenshot shown in the preview panel.
    #[serde(default)]
    preview: Option<String>,
    /// Path whose existence decides availability. Defaults to the last
    /// element of `command` that starts with `/`.
    #[serde(default)]
    check_path: Option<String>,
    /// Run inside a terminal emulator so console output (pixi setup, etc.)
    /// stays visible.
    #[serde(default)]
    in_terminal: bool,
    /// With `in_terminal`: keep the window open after the command exits
    /// ("Press Enter to close"), for tools that print a report and quit.
    #[serde(default)]
    hold_terminal: bool,
    /// Remove `~/.cache/fontconfig` before launching (stale-cache workaround
    /// used by the egui portals).
    #[serde(default)]
    clear_fontconfig: bool,
    /// Extra keywords matched by the search box (and the Ask box).
    #[serde(default)]
    tags: Vec<String>,
    /// Questions this tool answers, in the user's words ("did my sample
    /// move during the experiment"). Only the Ask box reads them: each word
    /// counts like a tag, and a question whose every word hits the same
    /// phrase gets a bonus.
    #[serde(default)]
    ask_examples: Vec<String>,
    /// The tool opens (or runs inside) a web browser. The Firefox profile
    /// lives on shared storage, so a browser running on another analysis
    /// machine makes such a launch fail: the profile lock is checked before
    /// launching and the preview panel offers "Fix browser issue". Unset:
    /// inferred from the command / tags (see `involves_browser`); `false`
    /// disables the check for tools that merely mention a browser.
    #[serde(default)]
    requires_browser: Option<bool>,
    /// Day (`YYYY-MM-DD`) the tool was added to the portal: its row wears a
    /// "NEW" badge for `NEW_BADGE_DAYS` days from then on, and drops it by
    /// itself afterwards (the key can stay in the file).
    #[serde(default)]
    added: Option<String>,
    /// Name of the production tool that does the same as this (beta) one:
    /// the row says to use that one instead, and its Launch button is
    /// disabled. Remove the key when the beta gets changes again.
    #[serde(default)]
    superseded_by: Option<String>,
}

/// How long an application counts as new after its `added` day.
const NEW_BADGE_DAYS: i64 = 31;

/// Days since 1970-01-01 of a `YYYY-MM-DD` date (proleptic Gregorian);
/// `None` when the text is not a valid calendar day.
fn days_from_iso(date: &str) -> Option<i64> {
    let b = date.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let y: i64 = date[0..4].parse().ok()?;
    let m: i64 = date[5..7].parse().ok()?;
    let d: i64 = date[8..10].parse().ok()?;
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let month_len = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    if d < 1 || d > month_len {
        return None;
    }
    // Howard Hinnant's days_from_civil.
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146097 + doe - 719468)
}

impl AppEntry {
    /// Wears the "NEW" badge on `today` (`YYYY-MM-DD`): added at most
    /// `NEW_BADGE_DAYS` days ago. A missing, malformed or future `added`
    /// (or an unknown `today`) shows no badge.
    fn is_new_on(&self, today: &str) -> bool {
        let Some(added) = self.added.as_deref().and_then(days_from_iso) else {
            return false;
        };
        let Some(today) = days_from_iso(today) else { return false };
        (0..NEW_BADGE_DAYS).contains(&(today - added))
    }

    fn checked_path(&self) -> Option<PathBuf> {
        if let Some(p) = &self.check_path {
            return Some(PathBuf::from(p));
        }
        self.command
            .iter()
            .rev()
            .find(|a| a.starts_with('/'))
            .map(PathBuf::from)
    }

    fn available(&self) -> bool {
        if self.superseded_by.is_some() {
            return false;
        }
        if self.url.is_some() {
            return true;
        }
        !self.command.is_empty()
            && self.checked_path().map(|p| p.exists()).unwrap_or(true)
    }

    /// Spawn the app detached. Returns the child (watched for a few seconds
    /// to surface immediate failures) and the log file capturing its output.
    /// `extra` arguments are appended to the command (ignored by `url`
    /// entries): the advisor gets the question typed in the Ask box.
    fn launch_with(&self, extra: &[String]) -> Result<(Child, Option<PathBuf>), String> {
        if self.command.is_empty() && self.url.is_none() {
            return Err(format!("{}: no command or url configured", self.name));
        }
        if self.clear_fontconfig {
            if let Some(home) = std::env::var_os("HOME") {
                let _ = std::fs::remove_dir_all(
                    Path::new(&home).join(".cache/fontconfig"),
                );
            }
        }

        let mut argv: Vec<String> = if let Some(url) = &self.url {
            let opener = find_url_opener().ok_or_else(|| {
                format!("{}: no browser opener (xdg-open/firefox) found", self.name)
            })?;
            vec![opener, url.clone()]
        } else {
            let mut argv = self.command.clone();
            argv.extend(extra.iter().cloned());
            argv
        };
        if self.in_terminal {
            if let Some((term, term_args)) = find_terminal() {
                let mut wrapped = vec![term];
                wrapped.extend(term_args);
                if self.hold_terminal {
                    let joined = argv
                        .iter()
                        .map(|a| shell_quote(a))
                        .collect::<Vec<_>>()
                        .join(" ");
                    wrapped.push("/bin/bash".to_owned());
                    wrapped.push("-c".to_owned());
                    wrapped.push(format!(
                        "{joined}; echo; read -r -p 'Press Enter to close...'"
                    ));
                } else {
                    wrapped.extend(argv);
                }
                argv = wrapped;
            } // no terminal emulator found: fall back to a plain spawn
        }

        let workdir = self
            .workdir
            .clone()
            .map(PathBuf::from)
            .or_else(|| {
                self.checked_path()
                    .and_then(|p| p.parent().map(PathBuf::from))
            })
            .unwrap_or_else(|| PathBuf::from("/"));

        // Capture the app's output in a per-app log so an immediate failure
        // has something to point at; fall back to /dev/null when the log
        // cannot be created (read-only home, etc.).
        let mut log_path: Option<PathBuf> = None;
        let mut stdio: Option<(Stdio, Stdio)> = None;
        if let Some(path) = launch_log_path(&self.name) {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            if let Ok(mut file) = std::fs::File::create(&path) {
                let _ = writeln!(file, "$ {}", argv.join(" "));
                if let Ok(clone) = file.try_clone() {
                    stdio = Some((Stdio::from(file), Stdio::from(clone)));
                    log_path = Some(path);
                }
            }
        }
        let (stdout, stderr) =
            stdio.unwrap_or_else(|| (Stdio::null(), Stdio::null()));

        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .current_dir(workdir)
            // Detach from the launcher's terminal so the app keeps running
            // (and stays quiet) after the portal exits.
            .stdin(Stdio::null())
            .stdout(stdout)
            .stderr(stderr);
        // Put the app in its own session so closing the portal (or its
        // terminal) never delivers SIGHUP/SIGINT/SIGTERM to launched apps.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        cmd.spawn()
            .map(|child| (child, log_path))
            .map_err(|e| format!("Cannot launch {}: {e}", argv[0]))
    }

    /// Does launching this app open (or depend on) a web browser? Explicit
    /// `requires_browser` wins; otherwise a URL entry or a browser-ish word
    /// in the command / tags. Decides the pre-launch profile-lock check, the
    /// "Fix browser issue" button in the preview panel and whether a fast
    /// failure is worth a cross-machine browser scan (`BROWSER_SCAN_SCRIPT`).
    fn involves_browser(&self) -> bool {
        if let Some(explicit) = self.requires_browser {
            return explicit;
        }
        if self.url.is_some() {
            return true;
        }
        let needles = [
            "firefox", "chrome", "chromium", "browser", "jupyter", "marimo",
            "portal", "website", "web",
        ];
        self.command
            .iter()
            .chain(self.tags.iter())
            .any(|s| {
                let s = s.to_lowercase();
                needles.iter().any(|n| s.contains(n))
            })
    }

    /// Every whitespace-separated token of the needle must match the name,
    /// description or a tag — so "ct recon" finds "CT Reconstruction" no
    /// matter how the words are split across the fields.
    fn matches(&self, needle: &str) -> bool {
        needle.split_whitespace().all(|token| {
            let token = token.to_lowercase();
            self.name.to_lowercase().contains(&token)
                || self.description.to_lowercase().contains(&token)
                || self.tags.iter().any(|t| t.to_lowercase().contains(&token))
                || self
                    .url
                    .as_ref()
                    .map(|u| u.to_lowercase().contains(&token))
                    .unwrap_or(false)
        })
    }
}

/// Warnings for entries that reference a category id with no `[[category]]`
/// block — they would silently render under the raw id otherwise — or an
/// instrument id with no `[[instrument]]` block, which would hide the entry
/// whatever the instrument selected.
fn validate_config(cfg: &Config) -> Vec<String> {
    let unknown_categories = cfg
        .apps
        .iter()
        .filter(|a| !cfg.categories.iter().any(|c| c.id == a.category))
        .map(|a| {
            format!(
                "\"{}\" references unknown category \"{}\"",
                a.name, a.category
            )
        });
    let unknown_instruments = cfg.apps.iter().flat_map(|a| {
        a.instruments
            .iter()
            .filter(|i| !cfg.instruments.iter().any(|known| known.id.eq_ignore_ascii_case(i)))
            .map(move |i| format!("\"{}\" lists unknown instrument \"{}\"", a.name, i))
    });
    let bad_added = cfg.apps.iter().filter_map(|a| {
        let added = a.added.as_deref()?;
        days_from_iso(added).is_none().then(|| {
            format!(
                "\"{}\" has added = \"{}\": not a YYYY-MM-DD date, no NEW badge shown",
                a.name, added
            )
        })
    });
    let bad_superseded = cfg.apps.iter().filter_map(|a| {
        let prod = a.superseded_by.as_deref()?;
        (!cfg.apps.iter().any(|b| b.name == prod)).then(|| {
            format!("\"{}\" has superseded_by = \"{prod}\": no application of that name", a.name)
        })
    });
    unknown_categories
        .chain(unknown_instruments)
        .chain(bad_added)
        .chain(bad_superseded)
        .collect()
}

/// Does a captured launch log look like a "browser already running / profile
/// locked" failure? Catches apps not flagged by `involves_browser` whose
/// output still names the lock.
fn log_mentions_browser_lock(log: &Option<PathBuf>) -> bool {
    let Some(path) = log else { return false };
    let Ok(text) = std::fs::read_to_string(path) else { return false };
    let text = text.to_lowercase();
    ["already running", "is in use", "singleton", "parentlock", "profile directory"]
        .iter()
        .any(|n| text.contains(n))
}

/// Single-quote a string for safe interpolation into a `bash -c` command.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Locate a program able to open a URL in the user's default browser.
fn find_url_opener() -> Option<String> {
    let path = std::env::var_os("PATH")?;
    for name in ["xdg-open", "firefox", "google-chrome", "chromium-browser"] {
        for dir in std::env::split_paths(&path) {
            let full = dir.join(name);
            if full.is_file() {
                return Some(full.to_string_lossy().into_owned());
            }
        }
    }
    None
}

/// Locate a terminal emulator on PATH; returns (path, pre-command args).
fn find_terminal() -> Option<(String, Vec<String>)> {
    let candidates: [(&str, &[&str]); 4] = [
        ("gnome-terminal", &["--"]),
        ("konsole", &["-e"]),
        ("xfce4-terminal", &["-x"]),
        ("xterm", &["-e"]),
    ];
    let path = std::env::var_os("PATH")?;
    for (name, args) in candidates {
        for dir in std::env::split_paths(&path) {
            let full = dir.join(name);
            if full.is_file() {
                return Some((
                    full.to_string_lossy().into_owned(),
                    args.iter().map(|s| s.to_string()).collect(),
                ));
            }
        }
    }
    None
}

fn config_path() -> PathBuf {
    if let Some(arg) = std::env::args().nth(1) {
        return PathBuf::from(arg);
    }
    if let Ok(env) = std::env::var("UNIFIED_LAUNCHER_CONFIG") {
        return PathBuf::from(env);
    }
    PathBuf::from(DEFAULT_CONFIG)
}

/// Load the config as this user sees it: without the categories reserved
/// for other users, and with the apps of one instrument only — `instrument`,
/// the one clicked in the selector, or this machine's when `None`.
fn load_config(path: &Path, instrument: Option<&str>) -> Result<Config, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    let mut cfg: Config =
        toml::from_str(&text).map_err(|e| format!("Bad TOML in {}: {e}", path.display()))?;
    cfg.restrict_to_user(&current_user());
    cfg.warnings = validate_config(&cfg);
    if let Some(id) = cfg.pick_instrument(instrument, &current_host()) {
        cfg.restrict_to_instrument(&id);
    }
    Ok(cfg)
}

fn config_mtime(path: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

// ---------------------------------------------------------------------------
// Per-user state (~/.cache/unified_launcher): launch history & logs
// ---------------------------------------------------------------------------

fn cache_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(|home| Path::new(&home).join(".cache/unified_launcher"))
}

fn launch_log_path(app_name: &str) -> Option<PathBuf> {
    let safe: String = app_name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    cache_dir().map(|d| d.join("logs").join(format!("{safe}.log")))
}

#[derive(Default, Serialize, Deserialize)]
struct RecentFile {
    #[serde(default)]
    entries: HashMap<String, RecentEntry>,
}

#[derive(Clone, Serialize, Deserialize)]
struct RecentEntry {
    count: u64,
    last_epoch: u64,
}

fn recent_path() -> Option<PathBuf> {
    cache_dir().map(|d| d.join("recent.toml"))
}

fn load_recent() -> RecentFile {
    recent_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|text| toml::from_str(&text).ok())
        .unwrap_or_default()
}

/// Best effort: an unwritable home only costs the launch history.
fn save_recent(recent: &RecentFile) {
    let Some(path) = recent_path() else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(text) = toml::to_string(recent) {
        let _ = std::fs::write(path, text);
    }
}

/// The user's starred applications (by name), kept per user next to the
/// launch history. Names rather than indices so the list survives config
/// edits; a name that no longer exists is simply not shown.
#[derive(Default, Serialize, Deserialize)]
struct FavoritesFile {
    #[serde(default)]
    names: Vec<String>,
}

impl FavoritesFile {
    fn contains(&self, name: &str) -> bool {
        self.names.iter().any(|n| n == name)
    }

    /// Star / unstar; returns the new state.
    fn toggle(&mut self, name: &str) -> bool {
        if let Some(pos) = self.names.iter().position(|n| n == name) {
            self.names.remove(pos);
            false
        } else {
            self.names.push(name.to_owned());
            true
        }
    }
}

fn favorites_path() -> Option<PathBuf> {
    cache_dir().map(|d| d.join("favorites.toml"))
}

fn load_favorites() -> FavoritesFile {
    favorites_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|text| toml::from_str(&text).ok())
        .unwrap_or_default()
}

/// Best effort: an unwritable home only costs the stars.
fn save_favorites(favorites: &FavoritesFile) {
    let Some(path) = favorites_path() else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(text) = toml::to_string(favorites) {
        let _ = std::fs::write(path, text);
    }
}

/// The `[[notice]]` ids this user pressed "Got it" on, kept next to the
/// favorites so a dismissed announcement stays hidden across sessions.
#[derive(Default, Serialize, Deserialize)]
struct DismissedFile {
    #[serde(default)]
    ids: Vec<String>,
}

fn dismissed_path() -> Option<PathBuf> {
    cache_dir().map(|d| d.join("dismissed_notices.toml"))
}

fn load_dismissed() -> DismissedFile {
    dismissed_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|text| toml::from_str(&text).ok())
        .unwrap_or_default()
}

/// Best effort: an unwritable home only brings the notice back next time.
fn save_dismissed(dismissed: &DismissedFile) {
    let Some(path) = dismissed_path() else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(text) = toml::to_string(dismissed) {
        let _ = std::fs::write(path, text);
    }
}

/// Today's local date as `YYYY-MM-DD` (via `date`, like `local_timestamp`);
/// empty when unavailable, which keeps every dated notice visible.
fn local_date() -> String {
    Command::new("date")
        .arg("+%Y-%m-%d")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .filter(|t| t.len() == 10)
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Shared usage database (`usage_db` in the config): one JSON line per launch
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct UsageRecord {
    /// Seconds since the Unix epoch (UTC).
    epoch: u64,
    /// Same instant as local ISO 8601 with UTC offset, e.g.
    /// `2026-09-09T13:42:07-04:00`.
    ts: String,
    user: String,
    /// Full name from the account database (GECOS field), empty if unknown.
    name: String,
    app: String,
    category: String,
    host: String,
    /// `command` or `url`.
    kind: &'static str,
}

fn current_user() -> String {
    ["USER", "LOGNAME"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
        .unwrap_or_else(|| format!("uid{}", unsafe { libc::getuid() }))
}

/// Turn a GECOS field into a display name. Classic GECOS is
/// `Full Name,room,phone,...` (first part); this site stores `Last, First`
/// instead, which is recognised (one comma, no digits) and reordered to
/// `First Last`.
fn gecos_display_name(gecos: &str) -> String {
    let parts: Vec<&str> = gecos.split(',').map(str::trim).collect();
    match parts.as_slice() {
        [last, first] if !first.is_empty() && !gecos.chars().any(|c| c.is_ascii_digit()) => {
            format!("{first} {last}")
        }
        [first, ..] => (*first).to_owned(),
        [] => String::new(),
    }
}

/// Full name of the current user from the passwd database (GECOS field),
/// empty when unavailable.
fn current_full_name() -> String {
    let mut buf = vec![0u8; 16 * 1024];
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    let rc = unsafe {
        libc::getpwuid_r(
            libc::getuid(),
            &mut pwd,
            buf.as_mut_ptr() as *mut libc::c_char,
            buf.len(),
            &mut result,
        )
    };
    if rc != 0 || result.is_null() || pwd.pw_gecos.is_null() {
        return String::new();
    }
    let gecos = unsafe { std::ffi::CStr::from_ptr(pwd.pw_gecos) };
    gecos_display_name(&gecos.to_string_lossy())
}

fn current_host() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|h| h.trim().to_owned())
        .filter(|h| !h.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_else(|| "unknown".to_owned())
}

/// Local ISO 8601 timestamp with UTC offset for the given epoch.
fn local_iso_timestamp(epoch: u64) -> String {
    let t = epoch as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe {
        libc::localtime_r(&t, &mut tm);
    }
    let sign = if tm.tm_gmtoff < 0 { '-' } else { '+' };
    let off = tm.tm_gmtoff.abs();
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{}{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec,
        sign,
        off / 3600,
        (off % 3600) / 60
    )
}

/// Append one launch record to `<usage_db>/records/<user>.jsonl`. One file
/// per user (in a sticky, world-writable directory) so concurrent launches
/// from different users and machines never write to the same file. Best
/// effort: any failure is silently ignored, a launch must never depend on
/// the shared filesystem being writable. Runs on its own thread so a slow
/// filesystem cannot stall the UI.
fn record_usage(
    usage_db: PathBuf,
    app_name: String,
    category: String,
    is_url: bool,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let epoch = epoch_now();
        let user = current_user();
        let record = UsageRecord {
            epoch,
            ts: local_iso_timestamp(epoch),
            user: user.clone(),
            name: current_full_name(),
            app: app_name,
            category,
            host: current_host(),
            kind: if is_url { "url" } else { "command" },
        };
        let Ok(line) = serde_json::to_string(&record) else { return };
        let dir = usage_db.join("records");
        let _ = std::fs::create_dir_all(&dir);
        let safe_user: String = user
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '.' { c } else { '_' })
            .collect();
        let path = dir.join(format!("{safe_user}.jsonl"));
        let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        else {
            return;
        };
        // The dashboard is built by another user: keep the file readable
        // whatever this user's umask is.
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644));
        let _ = writeln!(file, "{line}");
    })
}

#[cfg(test)]
mod usage_tests {
    use super::*;

    #[test]
    fn gecos_display_name_handles_site_and_classic_forms() {
        assert_eq!(gecos_display_name("Bilheux, Jean-Christophe"), "Jean-Christophe Bilheux");
        assert_eq!(gecos_display_name("Jane Doe,Room 12,555-1234,"), "Jane Doe");
        assert_eq!(gecos_display_name("Jane Doe"), "Jane Doe");
        assert_eq!(gecos_display_name(""), "");
        assert_eq!(gecos_display_name("Doe,"), "Doe");
    }

    #[test]
    fn record_usage_appends_one_json_line_per_launch() {
        let dir = std::env::temp_dir().join(format!(
            "unified_launcher_usage_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        record_usage(dir.clone(), "App One".into(), "rust".into(), false)
            .join()
            .unwrap();
        record_usage(dir.clone(), "Web \"Link\"".into(), "web".into(), true)
            .join()
            .unwrap();
        let path = dir.join("records").join(format!("{}.jsonl", current_user()));
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        let first: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(first["app"], "App One");
        assert_eq!(first["category"], "rust");
        assert_eq!(first["kind"], "command");
        assert_eq!(first["user"], current_user());
        assert!(first["name"].is_string());
        println!("full name recorded as: {:?}", first["name"]);
        assert_eq!(first["host"], current_host());
        assert!(first["epoch"].as_u64().unwrap() > 1_700_000_000);
        let ts = first["ts"].as_str().unwrap();
        assert_eq!(ts.len(), 25, "{ts}");
        assert_eq!(&ts[10..11], "T");
        let second: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(second["app"], "Web \"Link\"");
        assert_eq!(second["kind"], "url");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

fn epoch_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Textures
// ---------------------------------------------------------------------------

enum Preview {
    Missing,
    Loaded(egui::TextureHandle),
}

/// Longest side, in pixels, a texture is kept at: screenshots are often
/// 2000-3000 px (10-24 MB decoded) but are shown a few hundred points wide.
const PREVIEW_MAX_PX: u32 = 1000;
const BACKDROP_MAX_PX: u32 = 1600;
const LOGO_MAX_PX: u32 = 512;
/// Preview textures kept at once (least recently shown is dropped).
const PREVIEW_CACHE: usize = 8;

fn load_texture(
    ctx: &egui::Context,
    name: &str,
    bytes: &[u8],
    max_px: u32,
) -> Option<egui::TextureHandle> {
    let mut img = image::load_from_memory(bytes).ok()?;
    if img.width().max(img.height()) > max_px {
        img = img.resize(max_px, max_px, image::imageops::FilterType::Triangle);
    }
    let rgba = img.to_rgba8();
    let size = [rgba.width() as usize, rgba.height() as usize];
    let pixels = rgba.into_raw();
    let color_image = egui::ColorImage::from_rgba_unmultiplied(size, &pixels);
    Some(ctx.load_texture(name, color_image, egui::TextureOptions::LINEAR))
}

fn load_preview(ctx: &egui::Context, app: &AppEntry, idx: usize) -> Preview {
    let Some(path) = &app.preview else {
        return Preview::Missing;
    };
    let Ok(bytes) = std::fs::read(path) else {
        return Preview::Missing;
    };
    match load_texture(ctx, &format!("preview_{idx}"), &bytes, PREVIEW_MAX_PX) {
        Some(tex) => Preview::Loaded(tex),
        None => Preview::Missing,
    }
}

/// Paint an instrument's `backdrop`, faded, over `rect` (same layouts and
/// opacities as rust_normalization): `corner` puts the whole picture in the
/// lower right corner, partly out of the area; otherwise the picture covers
/// the area, cropped equally on both sides of what overflows.
fn paint_backdrop(
    painter: &egui::Painter,
    rect: egui::Rect,
    tex: &egui::TextureHandle,
    corner: bool,
    dark_mode: bool,
) {
    let [tw, th] = tex.size();
    let (tw, th) = (tw as f32, th as f32);
    if tw < 1.0 || th < 1.0 {
        return;
    }
    let tint = |alpha: f32| egui::Color32::from_white_alpha((alpha * 255.0) as u8);
    if corner {
        let size = (rect.height() * 0.9).min(rect.width() * 0.6).max(120.0);
        let center = egui::pos2(rect.right() - size * 0.42, rect.bottom() - size * 0.38);
        let scale = size / tw.max(th);
        painter.image(
            tex.id(),
            egui::Rect::from_center_size(center, egui::vec2(tw * scale, th * scale)),
            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
            tint(if dark_mode { 0.32 } else { 0.26 }),
        );
        return;
    }
    let scale = (rect.width() / tw).max(rect.height() / th);
    let (vw, vh) = (rect.width() / (tw * scale), rect.height() / (th * scale));
    painter.image(
        tex.id(),
        rect,
        egui::Rect::from_min_max(
            egui::pos2(0.5 - vw / 2.0, 0.5 - vh / 2.0),
            egui::pos2(0.5 + vw / 2.0, 0.5 + vh / 2.0),
        ),
        tint(if dark_mode { 0.20 } else { 0.14 }),
    );
}

// ---------------------------------------------------------------------------
// Application state
// ---------------------------------------------------------------------------
// Library versions (admin view)
// ---------------------------------------------------------------------------

/// Python snippet printing `{"python": "3.x.y", "packages": {name: version}}`
/// for every distribution visible to the interpreter it runs in.
const LIST_PACKAGES_PY: &str = r#"
import importlib.metadata as m, json, sys
pk = {}
for d in m.distributions():
    n = d.metadata['Name']
    if n:
        pk[n] = d.version
print(json.dumps({'python': sys.version.split()[0], 'packages': pk}))
"#;

/// Package-name normalisation (PEP 503): case-insensitive, `-`/`_`/`.` alike.
fn norm_pkg(name: &str) -> String {
    name.trim().to_lowercase().replace(['_', '.'], "-")
}

/// Python version + installed packages, sorted by name.
type PackageList = (String, Vec<(String, String)>);

fn list_env_packages(python: &str) -> Result<PackageList, String> {
    if !Path::new(python).is_file() {
        return Err("python executable not found".to_owned());
    }
    let out = Command::new(python)
        .args(["-c", LIST_PACKAGES_PY])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run python: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "python failed: {}",
            err.trim().lines().last().unwrap_or("(no output)")
        ));
    }
    let v: serde_json::Value =
        serde_json::from_slice(&out.stdout).map_err(|e| format!("bad output: {e}"))?;
    let pyver = v["python"].as_str().unwrap_or("?").to_owned();
    let mut pk: Vec<(String, String)> = v["packages"]
        .as_object()
        .map(|o| {
            o.iter()
                .map(|(k, v)| (k.clone(), v.as_str().unwrap_or("?").to_owned()))
                .collect()
        })
        .unwrap_or_default();
    pk.sort_by_key(|(n, _)| n.to_lowercase());
    Ok((pyver, pk))
}

/// Listing of one environment (`index` into `LibraryVersions::environments`).
struct EnvVersions {
    index: usize,
    result: Result<PackageList, String>,
}

/// Package listing of every configured environment, one thread each (a
/// python start-up on GPFS takes seconds; they run in parallel).
struct VersionsScan {
    rx: mpsc::Receiver<EnvVersions>,
    expected: usize,
    envs: Vec<EnvVersions>,
}

impl VersionsScan {
    fn start(lv: &LibraryVersions) -> Self {
        let (tx, rx) = mpsc::channel();
        for (index, env) in lv.environments.iter().enumerate() {
            let tx = tx.clone();
            let python = env.python.clone();
            std::thread::spawn(move || {
                let result = list_env_packages(&python);
                let _ = tx.send(EnvVersions { index, result });
            });
        }
        Self { rx, expected: lv.environments.len(), envs: Vec::new() }
    }

    fn poll(&mut self) {
        while let Ok(env) = self.rx.try_recv() {
            self.envs.push(env);
        }
    }

    fn running(&self) -> bool {
        self.envs.len() < self.expected
    }

    fn env(&self, index: usize) -> Option<&EnvVersions> {
        self.envs.iter().find(|e| e.index == index)
    }
}

/// Plain-text report (configured packages of every environment) for the
/// clipboard.
fn versions_report(lv: &LibraryVersions, scan: &VersionsScan) -> String {
    let mut out = String::new();
    for (i, env) in lv.environments.iter().enumerate() {
        out.push_str(&format!("{}\n  {}\n", env.name, env.python));
        match scan.env(i).map(|e| &e.result) {
            None => out.push_str("  (not read yet)\n"),
            Some(Err(e)) => out.push_str(&format!("  error: {e}\n")),
            Some(Ok((pyver, pk))) => {
                out.push_str(&format!("  python: {pyver}\n"));
                for want in &lv.packages {
                    let key = norm_pkg(want);
                    match pk.iter().find(|(n, _)| norm_pkg(n) == key) {
                        Some((n, v)) => out.push_str(&format!("  {n}: {v}\n")),
                        None => out.push_str(&format!("  {want}: not installed\n")),
                    }
                }
            }
        }
        out.push('\n');
    }
    out
}

/// iOS-style on/off switch.
fn toggle_switch(ui: &mut egui::Ui, on: &mut bool) -> egui::Response {
    let desired = ui.spacing().interact_size.y * egui::vec2(2.0, 1.0);
    let (rect, mut response) = ui.allocate_exact_size(desired, egui::Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    if ui.is_rect_visible(rect) {
        let t = ui.ctx().animate_bool_responsive(response.id, *on);
        let visuals = ui.style().interact_selectable(&response, *on);
        let rect = rect.expand(visuals.expansion);
        let radius = 0.5 * rect.height();
        let fill = if *on { theme::PRIMARY } else { visuals.bg_fill };
        ui.painter()
            .rect(rect, radius, fill, visuals.bg_stroke, egui::StrokeKind::Inside);
        let cx = egui::lerp((rect.left() + radius)..=(rect.right() - radius), t);
        let center = egui::pos2(cx, rect.center().y);
        ui.painter()
            .circle(center, 0.75 * radius, visuals.fg_stroke.color, visuals.fg_stroke);
    }
    response
}

/// The library-versions panel (admin view). Returns whether a (re)scan was
/// requested.
fn versions_panel(
    ui: &mut egui::Ui,
    lv: &LibraryVersions,
    scan: Option<&VersionsScan>,
    filter: &mut String,
) -> bool {
    if lv.environments.is_empty() {
        ui.vertical_centered(|ui| {
            ui.add_space(24.0);
            ui.label(
                egui::RichText::new(
                    "No environment configured: add a [library_versions] table with \
                     [[library_versions.environment]] entries to applications.toml",
                )
                .weak()
                .italics(),
            );
        });
        return false;
    }
    let mut refresh = false;
    let running = scan.map(|s| s.running()).unwrap_or(false);
    ui.horizontal(|ui| {
        if ui
            .add_enabled(!running, egui::Button::new("⟳ Refresh"))
            .on_hover_text("Read the environments again")
            .clicked()
        {
            refresh = true;
        }
        if let Some(scan) = scan {
            if ui
                .add_enabled(!running, egui::Button::new("📋 Copy report"))
                .on_hover_text("Copy the versions of the listed packages to the clipboard")
                .clicked()
            {
                ui.ctx().copy_text(versions_report(lv, scan));
            }
        }
        if running {
            ui.spinner();
            let done = scan.map(|s| s.envs.len()).unwrap_or(0);
            ui.label(
                egui::RichText::new(format!(
                    "Reading environment {} of {}…",
                    done + 1,
                    lv.environments.len()
                ))
                .weak(),
            );
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if !filter.is_empty() && ui.small_button("✖").clicked() {
                filter.clear();
            }
            ui.add(
                egui::TextEdit::singleline(filter)
                    .hint_text("Filter packages (e.g. neunorm)")
                    .desired_width(220.0),
            );
        });
    });
    ui.add_space(6.0);

    let filt = norm_pkg(filter);
    egui::ScrollArea::vertical()
        .id_salt("versions_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for (i, env) in lv.environments.iter().enumerate() {
                let result = scan.and_then(|s| s.env(i)).map(|e| &e.result);
                let title = match result {
                    Some(Ok((pyver, _))) => format!("{}  ·  Python {pyver}", env.name),
                    _ => env.name.clone(),
                };
                egui::CollapsingHeader::new(egui::RichText::new(title).strong())
                    .id_salt(("versions_env", i))
                    .default_open(true)
                    .show(ui, |ui| {
                        ui.label(egui::RichText::new(&env.python).weak().small());
                        ui.add_space(2.0);
                        match result {
                            None => {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label(egui::RichText::new("Reading…").weak());
                                });
                            }
                            Some(Err(e)) => {
                                ui.colored_label(theme::DANGER, format!("✖ {e}"));
                            }
                            Some(Ok((_, pk))) => {
                                let mut shown: HashSet<String> = HashSet::new();
                                let mut rows = 0;
                                egui::Grid::new(("versions_grid", i))
                                    .num_columns(2)
                                    .spacing([28.0, 4.0])
                                    .striped(true)
                                    .show(ui, |ui| {
                                        for want in &lv.packages {
                                            let key = norm_pkg(want);
                                            if !filt.is_empty() && !key.contains(&filt) {
                                                continue;
                                            }
                                            shown.insert(key.clone());
                                            rows += 1;
                                            match pk.iter().find(|(n, _)| norm_pkg(n) == key) {
                                                Some((n, v)) => {
                                                    ui.label(egui::RichText::new(n).strong());
                                                    ui.label(
                                                        egui::RichText::new(v)
                                                            .color(theme::primary_text(ui.visuals()))
                                                            .strong(),
                                                    );
                                                }
                                                None => {
                                                    ui.label(egui::RichText::new(want).strong());
                                                    ui.label(
                                                        egui::RichText::new("not installed")
                                                            .weak()
                                                            .italics(),
                                                    );
                                                }
                                            }
                                            ui.end_row();
                                        }
                                        // The other packages only when filtering;
                                        // the full list is behind the section below.
                                        if !filt.is_empty() {
                                            for (n, v) in pk {
                                                let key = norm_pkg(n);
                                                if shown.contains(&key) || !key.contains(&filt) {
                                                    continue;
                                                }
                                                rows += 1;
                                                ui.label(n);
                                                ui.label(v);
                                                ui.end_row();
                                            }
                                        }
                                    });
                                if rows == 0 {
                                    ui.label(
                                        egui::RichText::new("No package matches the filter")
                                            .weak()
                                            .italics(),
                                    );
                                }
                                if filt.is_empty() {
                                    egui::CollapsingHeader::new(format!("All {} packages", pk.len()))
                                        .id_salt(("versions_all", i))
                                        .default_open(false)
                                        .show(ui, |ui| {
                                            egui::Grid::new(("versions_all_grid", i))
                                                .num_columns(2)
                                                .spacing([28.0, 2.0])
                                                .striped(true)
                                                .show(ui, |ui| {
                                                    for (n, v) in pk {
                                                        ui.label(n);
                                                        ui.label(v);
                                                        ui.end_row();
                                                    }
                                                });
                                        });
                                }
                            }
                        }
                    });
                ui.add_space(4.0);
            }
        });
    refresh
}

// ---------------------------------------------------------------------------

/// A launched child watched for a short while so an immediate crash shows up
/// in the status bar; kept afterwards only to reap it when it exits.
struct PendingLaunch {
    name: String,
    child: Child,
    started: f64,
    log: Option<PathBuf>,
    /// Launching this app opens a browser — a fast failure triggers the
    /// cross-machine "where is my browser already running?" scan.
    browserish: bool,
}

/// What the "browser" report window is showing.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BrowserWindowKind {
    /// Checked before launching a browser tool: the Firefox profile lock
    /// names another analysis machine, so the launch was held back.
    LockedBeforeLaunch,
    /// A fast browser-related failure: where the browser is already running
    /// (profile lock symlink, or the cross-machine scan's report).
    Scan,
}

/// The pop-up window with a browser report and its action buttons.
struct BrowserWindow {
    kind: BrowserWindowKind,
    /// App whose launch triggered the window.
    app_name: String,
    report: String,
    /// `LockedBeforeLaunch`: index of the held-back app, for "Launch anyway".
    blocked: Option<usize>,
}

/// The scan report lists offending hosts as "[host] N process(es):" blocks.
fn scan_found_processes(report: &str) -> bool {
    report
        .lines()
        .any(|l| l.trim_start().starts_with('[') && l.contains("process(es):"))
}

/// Instant "where is my Firefox running" check: Firefox writes a `lock`
/// symlink inside each profile pointing to "ip:+pid" of the owning process,
/// so when the shared profile is locked by a session on ANOTHER machine the
/// symlink names that machine directly — no SSH scan needed. Returns a
/// report for the pop-up window, or None when no remote lock is held (a
/// lock held by this machine is harmless: firefox just opens a new tab).
fn firefox_remote_lock_report() -> Option<String> {
    let home = std::env::var("HOME").ok()?;
    let profiles = Path::new(&home).join(".mozilla/firefox");
    let local_ips: Vec<String> = Command::new("hostname")
        .arg("-I")
        .output()
        .ok()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .split_whitespace()
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let mut blocks = Vec::new();
    for entry in std::fs::read_dir(&profiles).ok()?.flatten() {
        let Ok(target) = std::fs::read_link(entry.path().join("lock")) else {
            continue;
        };
        let target = target.to_string_lossy().into_owned();
        let Some((ip, pid)) = target.split_once(":+") else {
            continue;
        };
        if ip.starts_with("127.") || local_ips.iter().any(|l| l == ip) {
            continue;
        }
        let host = Command::new("getent")
            .args(["hosts", ip])
            .output()
            .ok()
            .and_then(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .split_whitespace()
                    .nth(1)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| ip.to_owned());
        blocks.push(format!(
            "[{host}] ({ip}) firefox PID {pid} holds the profile lock\n    \
             (profile {})\n    to close it by hand:  ssh {host}  then  kill {pid}",
            entry.file_name().to_string_lossy(),
        ));
    }
    if blocks.is_empty() {
        None
    } else {
        blocks.push(
            "If Firefox is NOT actually running there, the lock is stale:\n    \
             delete the 'lock' and '.parentlock' files in that profile folder\n    \
             under ~/.mozilla/firefox/ (or click Fix browser issue, which\n    \
             moves the whole ~/.mozilla aside)."
                .to_owned(),
        );
        Some(blocks.join("\n\n"))
    }
}

/// "Fix browser issue": move `~/.mozilla` aside so Firefox starts with a
/// fresh profile. The profile sits on the shared home directory, so a Firefox
/// left running on another analysis machine holds its lock and every launch
/// here fails with "Firefox is already running". Renaming the directory (to
/// `~/.mozilla.bak-<timestamp>`) unblocks this machine at once, without SSH
/// access to the other hosts and without killing anything there: the remote
/// Firefox keeps running on the renamed folder until it is closed. A rename
/// also works while files inside are held open (an `rm -rf` on NFS would fail
/// with "Device or resource busy"), and it keeps bookmarks and saved logins
/// recoverable. Older backups made by this function are pruned down to
/// `MOZILLA_BACKUPS_KEPT`. Returns the status-bar message.
fn reset_firefox_profile() -> Result<String, String> {
    let home = std::env::var("HOME").map_err(|_| "HOME is not set".to_owned())?;
    let home = Path::new(&home);
    let profile = home.join(".mozilla");
    if std::fs::symlink_metadata(&profile).is_err() {
        return Ok("No ~/.mozilla found: the Firefox profile is already fresh — \
                   you can launch again"
            .to_owned());
    }
    let stamp = local_timestamp();
    let mut backup = home.join(format!(".mozilla.bak-{stamp}"));
    let mut n = 1;
    while std::fs::symlink_metadata(&backup).is_ok() {
        backup = home.join(format!(".mozilla.bak-{stamp}-{n}"));
        n += 1;
    }
    std::fs::rename(&profile, &backup)
        .map_err(|e| format!("Could not move {} aside: {e}", profile.display()))?;
    prune_mozilla_backups(home);
    Ok(format!(
        "Firefox profile reset (moved to {}) — you can launch again",
        backup.display()
    ))
}

/// Keep only the newest `MOZILLA_BACKUPS_KEPT` of the `~/.mozilla.bak-*`
/// folders created by `reset_firefox_profile` (the names sort by time).
/// A plain `~/.mozilla.bak` made by hand is never touched.
fn prune_mozilla_backups(home: &Path) {
    let Ok(entries) = std::fs::read_dir(home) else { return };
    let mut backups: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(".mozilla.bak-"))
        })
        .collect();
    backups.sort();
    for old in backups.iter().rev().skip(MOZILLA_BACKUPS_KEPT) {
        let _ = std::fs::remove_dir_all(old);
    }
}

/// Local time as `YYYYmmdd-HHMMSS` (via `date`, so the system time zone is
/// honoured without a chrono dependency); UTC epoch seconds as a fallback.
fn local_timestamp() -> String {
    Command::new("date")
        .arg("+%Y%m%d-%H%M%S")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .filter(|t| t.len() == 15)
        .unwrap_or_else(|| epoch_now().to_string())
}

#[cfg(test)]
mod new_badge_tests {
    use super::*;

    #[test]
    fn days_from_iso_counts_days_and_rejects_bad_dates() {
        assert_eq!(days_from_iso("1970-01-01"), Some(0));
        assert_eq!(days_from_iso("2000-03-01"), Some(11017));
        assert_eq!(
            days_from_iso("2027-01-01").unwrap() - days_from_iso("2026-12-01").unwrap(),
            31
        );
        assert_eq!(days_from_iso("2026-02-29"), None);
        assert_eq!(days_from_iso("2026-13-01"), None);
        assert_eq!(days_from_iso("soon"), None);
        assert_eq!(days_from_iso(""), None);
    }

    #[test]
    fn a_superseded_beta_cannot_be_launched() {
        let mut app: AppEntry =
            toml::from_str("name = \"a\"\ncategory = \"beta\"\ncommand = [\"/bin/true\"]").unwrap();
        assert!(app.available());
        app.superseded_by = Some("b".into());
        assert!(!app.available());
    }

    #[test]
    fn badge_lasts_a_month_from_the_added_day() {
        let mut app: AppEntry =
            toml::from_str("name = \"a\"\ncategory = \"rust\"\nadded = \"2026-12-01\"").unwrap();
        assert!(app.is_new_on("2026-12-01"));
        assert!(app.is_new_on("2026-12-31"));
        assert!(!app.is_new_on("2027-01-01"));
        assert!(!app.is_new_on("2026-11-30"));
        assert!(!app.is_new_on(""));
        app.added = Some("last week".into());
        assert!(!app.is_new_on("2026-12-01"));
        app.added = None;
        assert!(!app.is_new_on("2026-12-01"));
    }
}

#[cfg(test)]
mod notice_tests {
    use super::*;

    fn notice(until: Option<&str>) -> Notice {
        Notice { id: "n".into(), text: String::new(), until: until.map(str::to_owned), warning: false }
    }

    #[test]
    fn until_is_inclusive_and_malformed_dates_never_hide() {
        assert!(notice(None).active_on("2026-10-28"));
        assert!(notice(Some("2026-10-28")).active_on("2026-10-28"));
        assert!(!notice(Some("2026-10-27")).active_on("2026-10-28"));
        assert!(notice(Some("soon")).active_on("2026-10-28"));
        assert!(notice(Some("2026-10-27")).active_on(""));
    }
}

#[cfg(test)]
mod profile_reset_tests {
    use super::*;

    #[test]
    fn prune_keeps_newest_backups_and_hand_made_one() {
        let home = std::env::temp_dir().join(format!("launcher_prune_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        for name in [
            ".mozilla.bak",
            ".mozilla.bak-20260901-120000",
            ".mozilla.bak-20260902-120000",
            ".mozilla.bak-20260903-120000",
            ".mozilla.bak-20260904-120000",
            ".mozilla.bak-20260905-120000",
        ] {
            std::fs::create_dir_all(home.join(name).join("firefox")).unwrap();
        }
        prune_mozilla_backups(&home);
        let mut left: Vec<String> = std::fs::read_dir(&home)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(
            left,
            [
                ".mozilla.bak",
                ".mozilla.bak-20260903-120000",
                ".mozilla.bak-20260904-120000",
                ".mozilla.bak-20260905-120000",
            ]
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn timestamp_is_sortable() {
        let t = local_timestamp();
        assert_eq!(t.len(), 15, "{t}");
        assert_eq!(&t[8..9], "-");
        assert!(t.chars().filter(|c| c.is_ascii_digit()).count() == 14);
    }
}

/// The purple "🔧 Fix browser issue" button shared by the preview panel and
/// the report windows (same look as in the Jupyter / marimo portals).
/// Returns whether it was clicked.
fn fix_browser_button(ui: &mut egui::Ui) -> bool {
    ui.add(
        egui::Button::new(
            egui::RichText::new("\u{1F527} Fix browser issue").color(theme::TEXT_WHITE),
        )
        .fill(egui::Color32::from_rgb(138, 43, 226))
        .corner_radius(6.0)
        .min_size(egui::vec2(150.0, 28.0)),
    )
    .on_hover_text(
        "Move your Firefox profile (~/.mozilla) aside so Firefox starts fresh \
         here; the old profile is kept as ~/.mozilla.bak-<date>. Nothing is \
         killed on the other machines.",
    )
    .clicked()
}

/// One button of the header's instrument selector, drawn on the brand
/// green: the selected instrument is a white pill with green text, the
/// others are outlined in white.
fn instrument_button(ui: &mut egui::Ui, name: &str, active: bool) -> egui::Response {
    let (text, fill) = if active {
        (theme::PRIMARY_RICH, theme::TEXT_WHITE)
    } else {
        (theme::TEXT_WHITE, egui::Color32::TRANSPARENT)
    };
    ui.add(
        egui::Button::new(egui::RichText::new(name).strong().color(text))
            .fill(fill)
            .stroke(egui::Stroke::new(1.0, theme::TEXT_WHITE))
            .corner_radius(6.0)
            .min_size(egui::vec2(76.0, 28.0)),
    )
    .on_hover_text(if active {
        format!("Showing the applications for {name}")
    } else {
        format!("Show only the applications for {name}")
    })
}

struct App {
    config_path: PathBuf,
    config: Result<Config, String>,
    /// Mtime of the config when it was last (re)loaded, for auto-reload.
    config_mtime: Option<std::time::SystemTime>,
    config_warnings: Vec<String>,
    /// Notices this user dismissed with "Got it".
    dismissed: DismissedFile,
    /// Today (`YYYY-MM-DD`), read once at start-up for the notices' `until`.
    today: String,
    logo: Option<egui::TextureHandle>,
    /// Instrument backdrops by path, loaded when first shown (`None`: the
    /// file is missing or not a picture).
    backdrops: HashMap<String, Option<egui::TextureHandle>>,
    available: Vec<bool>,
    previews: HashMap<usize, Preview>,
    /// Preview indices, least recently shown first.
    preview_order: Vec<usize>,
    /// Index into apps of the entry shown in the preview panel (last hovered
    /// or keyboard-selected).
    selected: Option<usize>,
    /// Index into apps of the keyboard selection (↑/↓, launched by Enter).
    highlighted: Option<usize>,
    /// Scroll the highlighted row into view this frame (set on ↑/↓).
    scroll_to_highlight: bool,
    /// Category id filter; `None` shows every category.
    active_category: Option<String>,
    /// Instrument id clicked in the header's selector, for this session
    /// only: `None` at start, when the machine decides (the home directory
    /// is shared by the VENUS and MARS machines, so a remembered choice
    /// would follow the user to the other beamline).
    instrument: Option<String>,
    search: String,
    /// Give the search bar keyboard focus on the next frame (set at startup).
    focus_search: bool,
    /// Contents of the Ask box.
    ask: String,
    /// Position (in the suggestion list) of the keyboard selection under
    /// the Ask box; ↑/↓ move it while the box has focus, Enter launches it.
    ask_cursor: usize,
    /// Per-app searchable words for the Ask box, parallel to `cfg.apps`
    /// (rebuilt on reload).
    ask_index: Vec<ask::Haystack>,
    ask_synonyms: ask::Synonyms,
    status: Option<Result<String, String>>,
    /// Per-app time (egui clock) of the last launch, for the cooldown.
    last_launch: HashMap<usize, f64>,
    /// Launch history (per app name), shown as "Recently used".
    recent: RecentFile,
    /// Starred applications (per app name): the "Favorites" view / section.
    favorites: FavoritesFile,
    /// Ids of password-protected categories unlocked this session.
    unlocked: HashSet<String>,
    /// Contents of the password prompt shown for a locked category.
    password_input: String,
    /// A wrong password was just entered (shows the error line).
    password_wrong: bool,
    /// Give the password field keyboard focus on the next frame.
    focus_password: bool,
    /// Children being watched / reaped.
    pending: Vec<PendingLaunch>,
    /// Running cross-machine scan (app whose failure started it, report
    /// channel); see `BROWSER_SCAN_SCRIPT`.
    browser_scan: Option<(String, mpsc::Receiver<String>)>,
    /// The browser report window, when shown.
    browser_window: Option<BrowserWindow>,
    /// Admin switch: show the library versions instead of the app list.
    show_versions: bool,
    /// Package filter box of the library-versions panel.
    versions_filter: String,
    /// Package listing of every configured environment (running or done).
    versions: Option<VersionsScan>,
    /// "Launch anyway" was clicked for this app: skip the profile-lock check
    /// on the next launch.
    launch_anyway: Option<usize>,
    /// Egui times of the last config-mtime / availability checks.
    last_config_check: f64,
    last_availability_check: f64,
    /// The tutorial, in a window of its own.
    tutorial: tutorial::Tutorial,
    /// “Feedback”: its button and its window (see `feedback.rs`).
    feedback: feedback::Feedback,
}

impl App {
    fn new(config_path: PathBuf) -> Self {
        let mut app = Self {
            config_path,
            config: Err(String::new()),
            config_mtime: None,
            config_warnings: Vec::new(),
            dismissed: load_dismissed(),
            today: local_date(),
            logo: None,
            backdrops: HashMap::new(),
            available: Vec::new(),
            previews: HashMap::new(),
            preview_order: Vec::new(),
            selected: None,
            highlighted: None,
            scroll_to_highlight: false,
            active_category: None,
            instrument: None,
            search: String::new(),
            focus_search: true,
            ask: String::new(),
            ask_cursor: 0,
            ask_index: Vec::new(),
            ask_synonyms: ask::Synonyms::default(),
            status: None,
            last_launch: HashMap::new(),
            recent: load_recent(),
            favorites: load_favorites(),
            unlocked: HashSet::new(),
            password_input: String::new(),
            password_wrong: false,
            focus_password: false,
            pending: Vec::new(),
            browser_scan: None,
            browser_window: None,
            show_versions: false,
            tutorial: tutorial::Tutorial::default(),
            feedback: feedback::Feedback::default(),
            versions_filter: String::new(),
            versions: None,
            launch_anyway: None,
            last_config_check: 0.0,
            last_availability_check: 0.0,
        };
        app.reload(false);
        app
    }

    /// (Re)load the config, keeping the search, category filter and — when
    /// the app still exists — the preview/keyboard selection.
    fn reload(&mut self, announce: bool) {
        let selected_name = self.app_name(self.selected);
        let highlighted_name = self.app_name(self.highlighted);
        self.config = load_config(&self.config_path, self.instrument.as_deref());
        self.config_mtime = config_mtime(&self.config_path);
        self.previews.clear();
        self.preview_order.clear();
        // A launcher left open for days: the NEW badges and dated notices
        // follow the calendar at every reload.
        let today = local_date();
        if !today.is_empty() {
            self.today = today;
        }
        match &self.config {
            Ok(cfg) => {
                self.available = cfg.apps.iter().map(|a| a.available()).collect();
                self.config_warnings = cfg.warnings.clone();
                self.ask_synonyms = ask::Synonyms::new(&cfg.ask.synonyms);
                self.ask_index = cfg
                    .apps
                    .iter()
                    .map(|a| {
                        ask::Haystack::new(&a.name, &a.tags, &a.ask_examples, &a.description)
                    })
                    .collect();
                let position = |name: Option<String>| {
                    name.and_then(|n| cfg.apps.iter().position(|a| a.name == n))
                };
                self.selected = position(selected_name);
                self.highlighted = position(highlighted_name);
                // Back to the All view when the category shown is gone —
                // or has no application for the instrument just selected.
                if let Some(cat) = &self.active_category {
                    if cat != FAVORITES_VIEW
                        && (!cfg.categories.iter().any(|c| &c.id == cat)
                            || !cfg.apps.iter().any(|a| &a.category == cat))
                    {
                        self.active_category = None;
                    }
                }
            }
            Err(_) => {
                self.available.clear();
                self.config_warnings.clear();
                self.ask_index.clear();
                self.selected = None;
                self.highlighted = None;
            }
        }
        if announce {
            self.status = Some(Ok("Configuration reloaded".to_owned()));
        }
    }

    /// The header's instrument selector was clicked: show the applications
    /// of that instrument until the launcher is closed.
    fn set_instrument(&mut self, id: String) {
        self.instrument = Some(id);
        self.reload(false);
        if let Ok(cfg) = &self.config {
            let name = cfg
                .instruments
                .iter()
                .find(|i| Some(i.id.as_str()) == cfg.active_instrument.as_deref())
                .map(|i| i.name.as_str())
                .unwrap_or_default();
            self.status = Some(Ok(format!("Showing the {name} applications")));
        }
    }

    fn app_name(&self, idx: Option<usize>) -> Option<String> {
        match (&self.config, idx) {
            (Ok(cfg), Some(idx)) => cfg.apps.get(idx).map(|a| a.name.clone()),
            _ => None,
        }
    }

    /// Watch children: report a fast non-zero exit, silently reap the rest.
    /// A fast browser-related failure additionally starts the cross-machine
    /// scan showing where the already-running browser lives.
    fn poll_pending(&mut self, now: f64) {
        let mut failure: Option<(String, String, Option<PathBuf>, bool)> = None;
        self.pending.retain_mut(|p| match p.child.try_wait() {
            Ok(Some(exit)) => {
                if !exit.success() && now - p.started < FAILURE_WINDOW {
                    let code = exit
                        .code()
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "killed by signal".to_owned());
                    failure =
                        Some((p.name.clone(), code, p.log.clone(), p.browserish));
                }
                false
            }
            Ok(None) => true,
            Err(_) => false,
        });
        let Some((name, code, log, browserish)) = failure else { return };
        let mut msg = match &log {
            Some(log) => {
                format!("{name} exited (code {code}) — see {}", log.display())
            }
            None => format!("{name} exited (code {code})"),
        };
        if browserish || log_mentions_browser_lock(&log) {
            // The profile lock symlink answers instantly when present; only
            // fall back to the (slow, SSH-based) scan when it says nothing.
            if let Some(report) = firefox_remote_lock_report() {
                self.browser_window = Some(BrowserWindow {
                    kind: BrowserWindowKind::Scan,
                    app_name: name,
                    report,
                    blocked: None,
                });
                msg.push_str(
                    " — your browser is running on another machine (see the report window)",
                );
            } else if self.start_browser_scan(&name) {
                msg.push_str(
                    " — scanning the analysis machines for an already-running browser…",
                );
            }
        }
        self.status = Some(Err(msg));
    }

    /// Start `BROWSER_SCAN_SCRIPT` (list mode) in a background thread.
    /// Returns whether a scan was actually started (the script may be missing,
    /// or a scan may already be running).
    fn start_browser_scan(&mut self, app_name: &str) -> bool {
        if self.browser_scan.is_some() {
            return false; // one scan at a time
        }
        if !Path::new(BROWSER_SCAN_SCRIPT).is_file() {
            return false;
        }
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let report = match Command::new("/bin/bash")
                .arg(BROWSER_SCAN_SCRIPT)
                .arg("list")
                .output()
            {
                Ok(out) => {
                    let stdout = String::from_utf8_lossy(&out.stdout);
                    if stdout.trim().is_empty() {
                        String::from_utf8_lossy(&out.stderr).into_owned()
                    } else {
                        // Drop the script's closing "Re-run with 'kill'" hint:
                        // the window advises closing the browser on the listed
                        // machine instead (remote kills are unreliable).
                        match stdout.find("Re-run with 'kill'") {
                            Some(pos) => stdout[..pos].trim_end().to_owned(),
                            None => stdout.into_owned(),
                        }
                    }
                }
                Err(e) => format!("Could not run the scan script: {e}"),
            };
            let _ = tx.send(report);
        });
        self.browser_scan = Some((app_name.to_owned(), rx));
        true
    }

    /// Collect a finished scan's report; pop the window when it found the
    /// user's browser running somewhere.
    fn poll_browser_scan(&mut self) {
        let Some((app_name, rx)) = &self.browser_scan else { return };
        let report = match rx.try_recv() {
            Ok(report) => report,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                self.browser_scan = None;
                return;
            }
        };
        let app_name = app_name.clone();
        self.browser_scan = None;
        if scan_found_processes(&report) {
            self.status = Some(Err(format!(
                "{app_name}: your browser is already running on another machine \
                 (see the report window)"
            )));
            self.browser_window = Some(BrowserWindow {
                kind: BrowserWindowKind::Scan,
                app_name,
                report,
                blocked: None,
            });
        } else {
            self.status = Some(Ok(
                "No already-running Firefox/Chrome/Jupyter found on the analysis machines"
                    .to_owned(),
            ));
        }
    }

    /// "Fix browser issue": reset the Firefox profile (see
    /// `reset_firefox_profile`), report in the status bar and close the
    /// browser report window — its lock information is obsolete once the
    /// profile has been moved aside, and the user just launches again.
    fn fix_browser(&mut self) {
        self.status = Some(reset_firefox_profile());
        if self.status.as_ref().is_some_and(Result::is_ok) {
            self.browser_window = None;
        }
    }
}

// ---------------------------------------------------------------------------
// Application row (shared by the category list, "Favorites" and
// "Recently used")
// ---------------------------------------------------------------------------

/// What the user clicked inside an application row this frame.
#[derive(Default)]
struct RowClicks {
    launch: bool,
    /// The ☆ / ★ button: add to / remove from the favorites.
    star: bool,
}

/// The "NEW" pill next to the name of a recently added application.
fn new_badge(ui: &mut egui::Ui, app: &AppEntry) {
    egui::Frame::new()
        .fill(theme::WARNING)
        .corner_radius(8.0)
        .inner_margin(egui::Margin::symmetric(6, 1))
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new("NEW")
                    .strong()
                    .size(11.0)
                    .color(theme::TEXT_WHITE),
            );
        })
        .response
        .on_hover_text(format!(
            "Added to the portal on {}",
            app.added.as_deref().unwrap_or("?")
        ));
}

/// Returns the row's frame response and what was clicked in it.
fn app_row(
    ui: &mut egui::Ui,
    app: &AppEntry,
    available: bool,
    cooling: bool,
    highlighted: bool,
    favorite: bool,
    is_new: bool,
) -> (egui::Response, RowClicks) {
    let mut clicks = RowClicks::default();
    let mut frame = egui::Frame::group(ui.style())
        .corner_radius(6.0)
        .inner_margin(10.0)
        .fill(theme::surface_weak(ui.visuals()));
    if highlighted {
        frame = frame.stroke(egui::Stroke::new(2.0, theme::PRIMARY));
    }
    let group = frame.show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.set_width(ui.available_width() - 156.0);
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(&app.name).strong().size(16.0));
                    if is_new {
                        new_badge(ui, app);
                    }
                });
                if let Some(prod) = &app.superseded_by {
                    ui.colored_label(
                        theme::WARNING,
                        format!(
                            "⚠ Same as the production version: no need to use this one, \
                             use “{prod}” instead."
                        ),
                    );
                }
                ui.label(
                    egui::RichText::new(&app.description)
                        .color(theme::text_emphasis(ui.visuals())),
                );
            });
            ui.with_layout(
                egui::Layout::right_to_left(egui::Align::Center),
                |ui| {
                    ui.add_enabled_ui(available && !cooling, |ui| {
                        let label = if cooling {
                            "Launching..."
                        } else if app.url.is_some() {
                            "Open"
                        } else {
                            "Launch"
                        };
                        let mut button = egui::Button::new(
                            egui::RichText::new(label)
                                .color(theme::TEXT_WHITE)
                                .strong(),
                        )
                        .corner_radius(6.0)
                        .min_size(egui::vec2(100.0, 30.0));
                        if available && !cooling {
                            button = button.fill(theme::PRIMARY_RICH);
                        }
                        let hover = app.url.clone().unwrap_or_else(|| {
                            app.checked_path()
                                .map(|p| p.display().to_string())
                                .unwrap_or_else(|| app.command.join(" "))
                        });
                        let resp = ui
                            .add(button)
                            .on_hover_text(&hover)
                            .on_disabled_hover_text(if cooling {
                                "Starting, please wait...".to_owned()
                            } else if let Some(prod) = &app.superseded_by {
                                format!(
                                    "Identical to the production version: use “{prod}” instead"
                                )
                            } else {
                                format!("Not found: {hover}")
                            });
                        if resp.clicked() {
                            clicks.launch = true;
                        }
                    });
                    // Star toggle, left of the Launch button. Always
                    // enabled: an unavailable tool can still be starred.
                    let (glyph, hover, color) = if favorite {
                        ("★", "Remove from favorites", theme::WARNING)
                    } else {
                        ("☆", "Add to favorites", theme::text_emphasis(ui.visuals()))
                    };
                    let star = egui::Button::new(
                        egui::RichText::new(glyph).size(20.0).color(color),
                    )
                    .frame(false)
                    .min_size(egui::vec2(28.0, 30.0));
                    if ui.add(star).on_hover_text(hover).clicked() {
                        clicks.star = true;
                    }
                },
            );
        });
    });
    (group.response, clicks)
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.logo.is_none() {
            self.logo = load_texture(ctx, "imaging_logo", LOGO_BYTES, LOGO_MAX_PX);
        }
        let now = ctx.input(|i| i.time);
        self.tutorial.show(ctx);

        // ------------------------------------------------ global keyboard --
        // Consumed before any widget sees them, so the focused search bar
        // never swallows the list navigation keys. Not while the feedback
        // window is open: they are for its text (and Esc closes it).
        let (move_up, move_down, enter, escape) = if self.feedback.is_open() {
            (false, false, false, false)
        } else {
            ctx.input_mut(|i| {
                (
                    i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp),
                    i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown),
                    i.consume_key(egui::Modifiers::NONE, egui::Key::Enter),
                    i.consume_key(egui::Modifiers::NONE, egui::Key::Escape),
                )
            })
        };
        self.feedback.window(ctx);
        // The Ask box owns ↑/↓/Enter/Esc while it has focus and holds a
        // question; the filtered list gets them otherwise.
        let ask_field_id = egui::Id::new("ask_field");
        let ask_active =
            !self.ask.trim().is_empty() && ctx.memory(|m| m.has_focus(ask_field_id));
        if escape {
            if ask_active {
                self.ask.clear();
                self.ask_cursor = 0;
            } else if self.search.is_empty() {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            } else {
                self.search.clear();
                self.focus_search = true;
            }
        }

        // ------------------------------------------- background housekeeping
        self.poll_pending(now);
        self.poll_browser_scan();
        if let Some(scan) = &mut self.versions {
            scan.poll();
            if scan.running() {
                ctx.request_repaint_after(std::time::Duration::from_millis(200));
            }
        }
        if now - self.last_config_check >= CONFIG_CHECK_PERIOD {
            self.last_config_check = now;
            if config_mtime(&self.config_path) != self.config_mtime {
                self.reload(false);
                self.status =
                    Some(Ok("Configuration reloaded (file changed)".to_owned()));
            } else if now - self.last_availability_check >= AVAILABILITY_PERIOD {
                // Tools appear/disappear (installs, NFS mounts) without the
                // config changing — refresh the greyed-out state too.
                self.last_availability_check = now;
                if let Ok(cfg) = &self.config {
                    self.available =
                        cfg.apps.iter().map(|a| a.available()).collect();
                }
            }
        }

        // ------------------------------------------------ branded header ---
        // Id of the instrument clicked in the selector this frame.
        let mut instrument_request: Option<String> = None;
        egui::TopBottomPanel::top("top")
            .frame(
                egui::Frame::new()
                    .fill(theme::PRIMARY_RICH)
                    .inner_margin(egui::Margin::symmetric(16, 10)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        let title = match &self.config {
                            Ok(cfg) => cfg.title.clone(),
                            Err(_) => default_title(),
                        };
                        let subtitle = match &self.config {
                            Ok(cfg) => cfg.subtitle.clone(),
                            Err(_) => default_subtitle(),
                        };
                        ui.label(
                            egui::RichText::new(title)
                                .strong()
                                .size(22.0)
                                .color(theme::TEXT_WHITE),
                        );
                        ui.label(
                            egui::RichText::new(subtitle).color(theme::TEXT_WHITE),
                        );
                    });
                    ui.with_layout(
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            if let Some(tex) = &self.logo {
                                ui.add(
                                    egui::Image::from_texture(tex)
                                        .max_height(LOGO_MAX_HEIGHT),
                                );
                            }
                            // Instrument selector, left of the logo. The
                            // layout runs right to left: last one first.
                            let Ok(cfg) = &self.config else { return };
                            if cfg.instruments.is_empty() {
                                return;
                            }
                            ui.add_space(16.0);
                            for instrument in cfg.instruments.iter().rev() {
                                let active = cfg.active_instrument.as_deref()
                                    == Some(instrument.id.as_str());
                                if instrument_button(ui, &instrument.name, active).clicked()
                                    && !active
                                {
                                    instrument_request = Some(instrument.id.clone());
                                }
                            }
                            ui.label(
                                egui::RichText::new("Instrument").color(theme::TEXT_WHITE),
                            );
                        },
                    );
                });
            });
        if let Some(id) = instrument_request {
            self.set_instrument(id);
        }

        // --------------------------------------------------- status bar ---
        egui::TopBottomPanel::bottom("bottom").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if ui
                    .small_button("Reload config")
                    .on_hover_text(self.config_path.display().to_string())
                    .clicked()
                {
                    self.reload(true);
                }
                ui.separator();
                match &self.status {
                    Some(Ok(msg)) => {
                        ui.colored_label(theme::SUCCESS, msg);
                    }
                    Some(Err(msg)) => {
                        ui.colored_label(theme::DANGER, msg);
                    }
                    None => {
                        ui.colored_label(theme::text_emphasis(ui.visuals()), "Ready");
                    }
                }
                if !self.config_warnings.is_empty() {
                    ui.separator();
                    ui.colored_label(
                        theme::WARNING,
                        format!("⚠ {}", self.config_warnings.join("; ")),
                    )
                    .on_hover_text(
                        "Fix the category / instrument ids in applications.toml",
                    );
                }
            });
            ui.add_space(4.0);
        });

        // A config error replaces the whole body.
        let cfg = match &self.config {
            Ok(cfg) => cfg,
            Err(msg) => {
                let msg = msg.clone();
                egui::CentralPanel::default().show(ctx, |ui| {
                    // A long TOML error can outgrow a short window; scroll
                    // instead of clipping the advice at the bottom.
                    egui::ScrollArea::vertical()
                        .id_salt("config_error_scroll")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.add_space(24.0);
                            ui.vertical_centered(|ui| {
                                ui.colored_label(
                                    theme::DANGER,
                                    "Cannot load the application list",
                                );
                                ui.add_space(8.0);
                                ui.label(msg);
                                ui.add_space(8.0);
                                ui.label("Fix the file, then press \"Reload config\" below.");
                            });
                        });
                });
                // Keep watching the file so the fix is picked up on its own.
                ctx.request_repaint_after(std::time::Duration::from_secs(1));
                return;
            }
        };

        // Categories whose apps stay hidden until their password is typed.
        let locked: HashSet<&str> = cfg
            .categories
            .iter()
            .filter(|c| !c.passwords.is_empty() && !self.unlocked.contains(&c.id))
            .map(|c| c.id.as_str())
            .collect();

        // ---------------------------------------------------- notices ------
        // Announcements from the config, each with its own "Got it".
        let notices: Vec<Notice> = cfg
            .notices
            .iter()
            .filter(|n| n.active_on(&self.today) && !self.dismissed.ids.contains(&n.id))
            .cloned()
            .collect();
        if !notices.is_empty() {
            egui::TopBottomPanel::top("notices")
                .frame(
                    egui::Frame::new()
                        .fill(ctx.style().visuals.panel_fill)
                        .inner_margin(egui::Margin::symmetric(16, 6)),
                )
                .show(ctx, |ui| {
                    for notice in &notices {
                        let (icon, color) = if notice.warning {
                            ("⚠", theme::WARNING)
                        } else {
                            ("ℹ", theme::INFO)
                        };
                        egui::Frame::new()
                            .fill(color.gamma_multiply(0.12))
                            .stroke(egui::Stroke::new(1.0, color))
                            .corner_radius(4.0)
                            .inner_margin(egui::Margin::symmetric(10, 6))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    ui.label(egui::RichText::new(icon).color(color).size(18.0));
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui
                                                .button("Got it")
                                                .on_hover_text("Hide this notice (for you only)")
                                                .clicked()
                                            {
                                                self.dismissed.ids.push(notice.id.clone());
                                                save_dismissed(&self.dismissed);
                                            }
                                            ui.with_layout(
                                                egui::Layout::left_to_right(egui::Align::Center),
                                                |ui| {
                                                    ui.add(
                                                        egui::Label::new(&notice.text).wrap(),
                                                    );
                                                },
                                            );
                                        },
                                    );
                                });
                            });
                        ui.add_space(4.0);
                    }
                });
        }

        // ------------------------------------------------- search bar ------
        // Full-width bar under the header; the list below narrows live as the
        // user types. Focused at startup so typing filters right away.
        egui::TopBottomPanel::top("search_bar")
            .frame(
                egui::Frame::new()
                    .fill(ctx.style().visuals.panel_fill)
                    .inner_margin(egui::Margin::symmetric(16, 8)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("🔍").size(16.0));
                    ui.with_layout(
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            if tutorial_button::show(ui, "Tutorial", self.tutorial.is_open())
                                .on_hover_text(
                                    "What the portal offers, page by page: favorites, the Ask box, the keyboard shortcuts (opens in its own window)",
                                )
                                .clicked()
                            {
                                self.tutorial.toggle();
                            }
                            self.feedback.toolbar_button(ui);
                            theme::toggle_button(ui);
                            zoom::toggle_button(ui);
                            if !self.search.is_empty()
                                && ui
                                    .small_button("✖")
                                    .on_hover_text("Clear search (Esc)")
                                    .clicked()
                            {
                                self.search.clear();
                            }
                            let response = ui.add(
                                egui::TextEdit::singleline(&mut self.search)
                                    // Stable id: the ✖ button appearing/disappearing
                                    // before this widget must not change its identity,
                                    // or focus is lost after the first character.
                                    .id(egui::Id::new("search_field"))
                                    .hint_text(
                                        "Type to filter — arrow keys select, Enter launches, Esc clears",
                                    )
                                    .desired_width(ui.available_width()),
                            );
                            if self.focus_search {
                                response.request_focus();
                                self.focus_search = false;
                            }
                        },
                    );
                });
            });

        // ------------------------------------------------- ask box ---------
        // "What do you want to do?" — a forgiving ranked search (synonyms,
        // word stems, per-app example questions; see the `ask` module) whose
        // best hits are listed right under the box with the words that
        // matched. Hover a hit to preview it, click it to reveal it in the
        // list, or launch it straight from the row / with Enter.
        let mut ask_launch: Option<usize> = None;
        let mut ask_reveal: Option<usize> = None;
        // The advisor entry (`[ask] advisor`), when this user can see it;
        // `ask_advisor` = its button was clicked this frame.
        let advisor: Option<usize> = cfg.ask.advisor.as_deref().and_then(|name| {
            cfg.apps
                .iter()
                .position(|a| a.name == name && !locked.contains(a.category.as_str()))
        });
        let mut ask_advisor = false;
        let suggestions: Vec<ask::Suggestion> = if self.ask.trim().is_empty() {
            Vec::new()
        } else {
            // One row per application name: an app listed under several
            // categories keeps its first (unlocked) entry only.
            let mut seen: Vec<&str> = Vec::new();
            ask::rank(
                &self.ask,
                self.ask_index
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| !locked.contains(cfg.apps[*i].category.as_str())),
                &self.ask_synonyms,
            )
            .into_iter()
            .filter(|s| {
                let name = cfg.apps[s.index].name.as_str();
                if seen.contains(&name) {
                    return false;
                }
                seen.push(name);
                true
            })
            .take(ASK_SHOWN)
            .collect()
        };
        if ask_active && !suggestions.is_empty() {
            self.ask_cursor = self.ask_cursor.min(suggestions.len() - 1);
            if move_down {
                self.ask_cursor = (self.ask_cursor + 1).min(suggestions.len() - 1);
                self.selected = Some(suggestions[self.ask_cursor].index);
            }
            if move_up {
                self.ask_cursor = self.ask_cursor.saturating_sub(1);
                self.selected = Some(suggestions[self.ask_cursor].index);
            }
            if enter {
                ask_launch = Some(suggestions[self.ask_cursor].index);
            }
        }
        egui::TopBottomPanel::top("ask_bar")
            .frame(
                egui::Frame::new()
                    .fill(theme::surface_weak(&ctx.style().visuals))
                    .inner_margin(egui::Margin::symmetric(16, 8)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("💬").size(16.0));
                    ui.label(
                        egui::RichText::new("Ask")
                            .strong()
                            .color(theme::primary_text(ui.visuals())),
                    );
                    ui.with_layout(
                        egui::Layout::right_to_left(egui::Align::Center),
                        |ui| {
                            if let Some(idx) = advisor {
                                let tip = if self.ask.trim().is_empty() {
                                    format!(
                                        "Not sure which application to use? Open the {}: \
                                         give your IPTS, describe what you want to do, \
                                         and get the applications to use, step by step",
                                        cfg.apps[idx].name
                                    )
                                } else {
                                    format!(
                                        "Open the {} on this question: the whole \
                                         workflow, step by step, for your IPTS",
                                        cfg.apps[idx].name
                                    )
                                };
                                if ui
                                    .add(
                                        theme::primary_button(cfg.ask.advisor_label.as_str())
                                            .min_size(egui::vec2(110.0, 22.0)),
                                    )
                                    .on_hover_text(tip)
                                    .clicked()
                                {
                                    ask_advisor = true;
                                }
                            }
                            if !self.ask.is_empty()
                                && ui
                                    .small_button("✖")
                                    .on_hover_text("Clear the question (Esc)")
                                    .clicked()
                            {
                                self.ask.clear();
                                self.ask_cursor = 0;
                            }
                            let response = ui.add(
                                egui::TextEdit::singleline(&mut self.ask)
                                    .id(ask_field_id)
                                    .hint_text(
                                        "Describe what you want to do, e.g. \"tiff integrated images over a stack of runs\"",
                                    )
                                    .desired_width(ui.available_width()),
                            );
                            if response.changed() {
                                self.ask_cursor = 0;
                            }
                        },
                    );
                });
                if self.ask.trim().is_empty() {
                    return;
                }
                ui.add_space(4.0);
                if suggestions.is_empty() {
                    ui.label(
                        egui::RichText::new(
                            "Nothing matches — try naming the data (tiff, nexus, runs…) \
                             or the task (normalize, reconstruct, align, plot…)",
                        )
                        .italics()
                        .color(theme::text_emphasis(ui.visuals())),
                    );
                    if let Some(idx) = advisor {
                        if ui
                            .link(format!(
                                "…or describe it in the {}, which suggests a whole workflow",
                                cfg.apps[idx].name
                            ))
                            .clicked()
                        {
                            ask_advisor = true;
                        }
                    }
                    return;
                }
                ui.label(
                    egui::RichText::new(if suggestions.len() == 1 {
                        "Best match:".to_owned()
                    } else {
                        format!(
                            "Best {} matches — arrow keys select, Enter launches:",
                            suggestions.len()
                        )
                    })
                    .small()
                    .color(theme::text_emphasis(ui.visuals())),
                );
                for (pos, s) in suggestions.iter().enumerate() {
                    let app = &cfg.apps[s.index];
                    let available = self.available.get(s.index).copied().unwrap_or(false);
                    let cooling = self
                        .last_launch
                        .get(&s.index)
                        .map(|t| now - t < LAUNCH_COOLDOWN)
                        .unwrap_or(false);
                    let category = cfg
                        .categories
                        .iter()
                        .find(|c| c.id == app.category)
                        .map(|c| c.name.as_str())
                        .unwrap_or(app.category.as_str());
                    ui.horizontal(|ui| {
                        let row = ui
                            .selectable_label(
                                pos == self.ask_cursor,
                                egui::RichText::new(&app.name).strong(),
                            )
                            .on_hover_text(&app.description);
                        ui.label(
                            egui::RichText::new(format!(
                                "{category} · matches: {}",
                                s.matched.join(", ")
                            ))
                            .small()
                            .color(theme::text_emphasis(ui.visuals())),
                        );
                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                let verb = if app.url.is_some() { "Open" } else { "Launch" };
                                if ui
                                    .add_enabled(
                                        available && !cooling,
                                        // Compact: five of these sit above
                                        // the list, so no full-size button.
                                        theme::primary_button(verb)
                                            .min_size(egui::vec2(80.0, 22.0)),
                                    )
                                    .clicked()
                                {
                                    ask_launch = Some(s.index);
                                }
                            },
                        );
                        if row.hovered() {
                            self.selected = Some(s.index);
                        }
                        if row.clicked() {
                            self.ask_cursor = pos;
                            ask_reveal = Some(s.index);
                        }
                    });
                }
                if let Some(idx) = advisor {
                    if ui
                        .link(format!(
                            "Need the whole workflow, step by step? Open this question in the {}",
                            cfg.apps[idx].name
                        ))
                        .clicked()
                    {
                        ask_advisor = true;
                    }
                }
            });
        if let Some(idx) = ask_reveal {
            // Show the app where it lives: full list, its category, row
            // highlighted and scrolled into view, preview panel on it.
            self.search.clear();
            self.active_category = None;
            self.highlighted = Some(idx);
            self.selected = Some(idx);
            self.scroll_to_highlight = true;
        }

        // -------------------------------------------- keyboard navigation --
        // The filtered list (indices into cfg.apps), in display order.
        let favorites_view = self.active_category.as_deref() == Some(FAVORITES_VIEW);
        // In the Favorites view an app listed under several categories
        // (same name) is shown once, under its first config entry.
        let mut seen_favorites: Vec<&str> = Vec::new();
        let visible: Vec<usize> = cfg
            .apps
            .iter()
            .enumerate()
            .filter(|(_, a)| {
                if locked.contains(a.category.as_str()) || !a.matches(&self.search) {
                    return false;
                }
                match self.active_category.as_deref() {
                    None => true,
                    Some(FAVORITES_VIEW) => {
                        if !self.favorites.contains(&a.name)
                            || seen_favorites.contains(&a.name.as_str())
                        {
                            return false;
                        }
                        seen_favorites.push(a.name.as_str());
                        true
                    }
                    Some(c) => a.category == c,
                }
            })
            .map(|(i, _)| i)
            .collect();

        // The "Favorites" rows shown at the top of the All view (config
        // order, first entry per name, locked categories hidden). Like the
        // recent rows below they are dropped from their category group.
        let mut favorite_rows: Vec<usize> = Vec::new();
        if self.active_category.is_none() && self.search.is_empty() {
            let mut seen: Vec<&str> = Vec::new();
            favorite_rows = cfg
                .apps
                .iter()
                .enumerate()
                .filter(|(_, a)| {
                    if locked.contains(a.category.as_str())
                        || !self.favorites.contains(&a.name)
                        || seen.contains(&a.name.as_str())
                    {
                        return false;
                    }
                    seen.push(a.name.as_str());
                    true
                })
                .map(|(i, _)| i)
                .collect();
        }
        let favorite_names: Vec<&str> = favorite_rows
            .iter()
            .map(|&i| cfg.apps[i].name.as_str())
            .collect();

        // The "Recently used" rows shown at the top of the All view. Apps
        // listed there are dropped from their category group below so every
        // app appears exactly once.
        let mut recent_rows: Vec<usize> = Vec::new();
        if self.active_category.is_none() && self.search.is_empty() {
            // An app can be listed in several categories under the same
            // name; keep only its first config entry so the recent section
            // never shows duplicates.
            let mut seen: Vec<&str> = Vec::new();
            let mut by_time: Vec<(usize, u64)> = cfg
                .apps
                .iter()
                .enumerate()
                .filter_map(|(i, a)| {
                    if locked.contains(a.category.as_str())
                        || seen.contains(&a.name.as_str())
                        || favorite_names.contains(&a.name.as_str())
                    {
                        return None;
                    }
                    seen.push(a.name.as_str());
                    self.recent.entries.get(&a.name).map(|e| (i, e.last_epoch))
                })
                .collect();
            by_time.sort_by(|a, b| b.1.cmp(&a.1));
            by_time.truncate(RECENT_SHOWN);
            recent_rows = by_time.into_iter().map(|(i, _)| i).collect();
        }
        let recent_names: Vec<&str> = recent_rows
            .iter()
            .map(|&i| cfg.apps[i].name.as_str())
            .collect();

        // Keyboard order follows the display: favorite rows, recent rows,
        // then the category groups (minus the apps already shown above).
        let display_order: Vec<usize> = favorite_rows
            .iter()
            .chain(recent_rows.iter())
            .copied()
            .chain(visible.iter().copied().filter(|&i| {
                let name = cfg.apps[i].name.as_str();
                !favorite_names.contains(&name) && !recent_names.contains(&name)
            }))
            .collect();

        let mut launch_request: Option<usize> = None;
        // Index of the app whose ☆ / ★ was clicked this frame.
        let mut star_request: Option<usize> = None;
        if let Some(idx) = ask_launch {
            launch_request = Some(idx);
        }
        // The advisor starts on the question typed in the Ask box.
        let mut advisor_args: Vec<String> = Vec::new();
        if let (true, Some(idx)) = (ask_advisor, advisor) {
            launch_request = Some(idx);
            let question = self.ask.trim();
            if !question.is_empty() {
                advisor_args = vec!["--ask".to_owned(), question.to_owned()];
            }
        }
        if (move_up || move_down) && !ask_active && !display_order.is_empty() {
            let pos = self
                .highlighted
                .and_then(|h| display_order.iter().position(|&i| i == h));
            let new_pos = match pos {
                Some(p) if move_down => (p + 1).min(display_order.len() - 1),
                Some(p) => p.saturating_sub(1),
                None => 0,
            };
            self.highlighted = Some(display_order[new_pos]);
            self.selected = self.highlighted;
            self.scroll_to_highlight = true;
        }
        if enter && !ask_active {
            // Enter launches the keyboard selection; with none, the first
            // match — but only while searching, so a stray Enter on the
            // full list never launches something by accident.
            launch_request = self
                .highlighted
                .filter(|h| visible.contains(h))
                .or_else(|| {
                    if self.search.is_empty() {
                        None
                    } else {
                        visible.first().copied()
                    }
                });
        }

        // ---------------------------------------------- category sidebar ---
        let mut clicked_category: Option<Option<String>> = None;
        // One sidebar row per category; `true` when it was clicked.
        let active_category = self.active_category.as_deref();
        let category_row = |ui: &mut egui::Ui, cat: &Category| -> bool {
            let count = cfg.apps.iter().filter(|a| a.category == cat.id).count();
            let is_active = active_category == Some(cat.id.as_str());
            let label = if locked.contains(cat.id.as_str()) {
                format!("🔒 {}", cat.name)
            } else {
                format!("{}  ({count})", cat.name)
            };
            ui.selectable_label(is_active, label).clicked()
        };
        // The bottom of the sidebar is pinned, apart from the regular list
        // that scrolls above it: first the password-protected categories
        // (`passwords = [...]`, e.g. Restricted and Beta) in a sub-section
        // of their own, then — under another separator — the categories
        // reserved to listed users (`users = [...]`, e.g. CIS).
        let (reserved, open): (Vec<&Category>, Vec<&Category>) =
            cfg.categories.iter().partition(|c| !c.users.is_empty());
        let (protected, regular): (Vec<&Category>, Vec<&Category>) =
            open.into_iter().partition(|c| !c.passwords.is_empty());
        // ------------------------------------------------------ backdrop ---
        // What the bars leave is the body: categories, list and preview.
        // Its three panels are transparent and share the fill painted here,
        // so the picture of the selected instrument (`backdrop` of its
        // `[[instrument]]`) sits faded behind all of them.
        let body = ctx.available_rect();
        let body_painter =
            ctx.layer_painter(egui::LayerId::background()).with_clip_rect(body);
        body_painter.rect_filled(body, 0.0, ctx.style().visuals.panel_fill);
        let active_instrument = cfg
            .instruments
            .iter()
            .find(|i| Some(i.id.as_str()) == cfg.active_instrument.as_deref());
        if let Some(instrument) = active_instrument {
            if let Some(path) = &instrument.backdrop {
                let tex = self.backdrops.entry(path.clone()).or_insert_with(|| {
                    std::fs::read(path)
                        .ok()
                        .and_then(|bytes| load_texture(ctx, &format!("backdrop_{path}"), &bytes, BACKDROP_MAX_PX))
                });
                if let Some(tex) = tex {
                    paint_backdrop(
                        &body_painter,
                        body,
                        tex,
                        instrument.backdrop_fit.eq_ignore_ascii_case("corner"),
                        ctx.style().visuals.dark_mode,
                    );
                }
            }
        }
        let side_frame =
            egui::Frame::side_top_panel(&ctx.style()).fill(egui::Color32::TRANSPARENT);
        let central_frame =
            egui::Frame::central_panel(&ctx.style()).fill(egui::Color32::TRANSPARENT);

        egui::SidePanel::left("categories")
            .frame(side_frame)
            .exact_width(CATEGORY_PANEL_WIDTH)
            .resizable(false)
            .show(ctx, |ui| {
                if !reserved.is_empty() || !protected.is_empty() {
                    egui::TopBottomPanel::bottom("reserved_categories")
                        .frame(egui::Frame::new())
                        .show_separator_line(false)
                        .show_inside(ui, |ui| {
                            for group in [&protected, &reserved] {
                                if group.is_empty() {
                                    continue;
                                }
                                ui.separator();
                                ui.add_space(6.0);
                                for cat in group {
                                    if category_row(ui, cat) {
                                        clicked_category = Some(Some(cat.id.clone()));
                                    }
                                }
                                ui.add_space(6.0);
                            }
                            ui.add_space(4.0);
                        });
                }
                // Many categories (or the large-text mode) can outgrow a
                // short window; scroll instead of clipping the last ones.
                egui::CentralPanel::default()
                    .frame(egui::Frame::new())
                    .show_inside(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("categories_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.add_space(12.0);
                        ui.label(theme::section_heading("Categories"));
                        ui.add_space(6.0);
                        let total = cfg
                            .apps
                            .iter()
                            .filter(|a| !locked.contains(a.category.as_str()))
                            .count();
                        if ui
                            .selectable_label(
                                self.active_category.is_none(),
                                format!("All applications  ({total})"),
                            )
                            .clicked()
                        {
                            clicked_category = Some(None);
                        }
                        let favorite_count = cfg
                            .apps
                            .iter()
                            .filter(|a| {
                                !locked.contains(a.category.as_str())
                                    && self.favorites.contains(&a.name)
                            })
                            .map(|a| a.name.as_str())
                            .collect::<HashSet<_>>()
                            .len();
                        if ui
                            .selectable_label(
                                favorites_view,
                                format!("★ Favorites  ({favorite_count})"),
                            )
                            .on_hover_text("Your starred applications (☆ on a row)")
                            .clicked()
                        {
                            clicked_category = Some(Some(FAVORITES_VIEW.to_owned()));
                        }
                        ui.add_space(4.0);
                        for cat in &regular {
                            // Nothing for the selected instrument: no row.
                            if cfg.active_instrument.is_some()
                                && !cfg.apps.iter().any(|a| a.category == cat.id)
                            {
                                continue;
                            }
                            if category_row(ui, cat) {
                                clicked_category = Some(Some(cat.id.clone()));
                            }
                        }
                    });
                    });
            });

        // "Fix browser issue" clicks (preview panel, report window) are
        // collected here and started after the config borrow ends.
        let mut fix_clicked = false;

        // ------------------------------------------------- preview panel ---
        egui::SidePanel::right("preview_panel")
            .frame(side_frame)
            .exact_width(PREVIEW_PANEL_WIDTH)
            .resizable(false)
            .show(ctx, |ui| {
                ui.add_space(12.0);
                let Some(idx) = self.selected else {
                    ui.vertical_centered(|ui| {
                        ui.add_space(24.0);
                        ui.label(
                            egui::RichText::new("Hover an application to preview it")
                                .weak()
                                .italics(),
                        );
                    });
                    return;
                };
                let Some(app) = cfg.apps.get(idx) else {
                    return;
                };
                // The screenshot adapts to the remaining height, but a long
                // description can outgrow a short window. The panel height
                // is measured before entering the scroll area — inside it
                // the available height is unbounded — and the minimum image
                // height below is what makes the scroll bar appear.
                let panel_h = ui.available_height();
                egui::ScrollArea::vertical()
                    .id_salt("preview_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        // The text sits on a card, like the rows of the
                        // list, to stay readable over the backdrop.
                        egui::Frame::group(ui.style())
                            .corner_radius(6.0)
                            .inner_margin(10.0)
                            .fill(theme::surface_weak(ui.visuals()))
                            .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.vertical_centered(|ui| {
                                ui.label(egui::RichText::new(&app.name).strong().size(16.0));
                            });
                            ui.add_space(6.0);
                            if !app.description.is_empty() {
                                ui.label(
                                    egui::RichText::new(&app.description)
                                        .color(theme::text_emphasis(ui.visuals())),
                                );
                                ui.add_space(4.0);
                            }
                            if !app.tags.is_empty() {
                                ui.label(
                                    egui::RichText::new(format!("Tags: {}", app.tags.join(", ")))
                                        .weak()
                                        .small(),
                                );
                                ui.add_space(4.0);
                            }
                            ui.label(
                                egui::RichText::new(
                                    app.url.clone().unwrap_or_else(|| app.command.join(" ")),
                                )
                                .weak()
                                .small()
                                .monospace(),
                            );
                            if app.involves_browser() {
                                // Browser tools fail when the shared Firefox
                                // profile is locked by a session on another
                                // machine: offer the fix right where the tool
                                // is launched from.
                                ui.add_space(8.0);
                                ui.label(
                                    egui::RichText::new(
                                        "\u{1F310} Opens in your web browser. If the \
                                         browser refuses to open (\"Firefox is \
                                         already running\"), fix it here first:",
                                    )
                                    .small()
                                    .color(theme::text_emphasis(ui.visuals())),
                                );
                                ui.add_space(4.0);
                                if fix_browser_button(ui) {
                                    fix_clicked = true;
                                }
                            }
                        });
                        ui.add_space(8.0);
                        if !self.previews.contains_key(&idx) {
                            let preview = load_preview(ctx, app, idx);
                            self.previews.insert(idx, preview);
                        }
                        self.preview_order.retain(|&i| i != idx);
                        self.preview_order.push(idx);
                        while self.preview_order.len() > PREVIEW_CACHE {
                            let old = self.preview_order.remove(0);
                            self.previews.remove(&old);
                        }
                        let image_h = (panel_h
                            - ui.min_rect().height()
                            - ui.spacing().item_spacing.y
                            - 12.0)
                            .max(120.0);
                        match self.previews.get(&idx) {
                            Some(Preview::Loaded(tex)) => {
                                ui.vertical_centered(|ui| {
                                    ui.add(
                                        egui::Image::from_texture(tex)
                                            .max_width(ui.available_width())
                                            .max_height(image_h),
                                    );
                                });
                            }
                            _ => {
                                ui.vertical_centered(|ui| {
                                    ui.add_space(24.0);
                                    ui.label(
                                        egui::RichText::new("No preview available")
                                            .weak()
                                            .italics(),
                                    );
                                });
                            }
                        }
                    });
            });

        // ------------------------------------------------- application list
        let mut versions_request = false;
        egui::CentralPanel::default().frame(central_frame).show(ctx, |ui| {
            ui.add_space(8.0);

            // A locked category shows a password prompt instead of its apps.
            let locked_cat = self
                .active_category
                .as_deref()
                .filter(|c| locked.contains(*c))
                .and_then(|c| cfg.categories.iter().find(|cat| cat.id == c));
            if let Some(cat) = locked_cat {
                // The prompt is taller than a very short window (especially
                // in the large-text mode); scroll instead of clipping the
                // Unlock button off the bottom.
                egui::ScrollArea::vertical()
                    .id_salt("unlock_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| ui.vertical_centered(|ui| {
                    ui.add_space(48.0);
                    ui.label(egui::RichText::new("🔒").size(40.0));
                    ui.add_space(8.0);
                    ui.label(
                        egui::RichText::new(format!("{} is protected", cat.name))
                            .strong()
                            .size(18.0),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new("Enter the password to show its applications")
                            .color(theme::text_emphasis(ui.visuals())),
                    );
                    ui.add_space(12.0);
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut self.password_input)
                            .password(true)
                            .hint_text("Password")
                            .desired_width(220.0),
                    );
                    if self.focus_password {
                        response.request_focus();
                        self.focus_password = false;
                    }
                    ui.add_space(8.0);
                    // `enter` is consumed globally before any widget sees it;
                    // while this prompt is shown the app list is empty, so it
                    // can only mean "submit the password".
                    let submitted = ui
                        .add(
                            egui::Button::new(
                                egui::RichText::new("Unlock")
                                    .color(theme::TEXT_WHITE)
                                    .strong(),
                            )
                            .fill(theme::PRIMARY_RICH)
                            .corner_radius(6.0)
                            .min_size(egui::vec2(100.0, 30.0)),
                        )
                        .clicked()
                        || enter;
                    if submitted {
                        let typed = self.password_input.trim().to_lowercase();
                        if !typed.is_empty()
                            && cat
                                .passwords
                                .iter()
                                .any(|p| p.to_lowercase() == typed)
                        {
                            self.unlocked.insert(cat.id.clone());
                            self.password_wrong = false;
                            self.status =
                                Some(Ok(format!("{} unlocked", cat.name)));
                        } else {
                            self.password_wrong = true;
                            self.focus_password = true;
                        }
                        self.password_input.clear();
                    }
                    if self.password_wrong {
                        ui.add_space(8.0);
                        ui.colored_label(theme::DANGER, "Wrong password, try again");
                    }
                }));
                return;
            }

            // An unlocked password-protected category offers the admin
            // "library versions" switch; on, it replaces the app list.
            let admin_cat = self
                .active_category
                .as_deref()
                .and_then(|c| cfg.categories.iter().find(|cat| cat.id == c))
                .filter(|cat| !cat.passwords.is_empty());
            if admin_cat.is_some() {
                ui.horizontal(|ui| {
                    ui.add_space(4.0);
                    if toggle_switch(ui, &mut self.show_versions).changed()
                        && self.show_versions
                        && self.versions.is_none()
                    {
                        versions_request = true;
                    }
                    ui.label(egui::RichText::new("Show library versions").strong());
                    ui.label(
                        egui::RichText::new(
                            "— Python packages installed in each environment (NeuNorm, marimo…)",
                        )
                        .weak(),
                    );
                });
                ui.add_space(6.0);
                if self.show_versions {
                    if versions_panel(
                        ui,
                        &cfg.library_versions,
                        self.versions.as_ref(),
                        &mut self.versions_filter,
                    ) {
                        versions_request = true;
                    }
                    return;
                }
                ui.separator();
                ui.add_space(4.0);
            }

            if visible.is_empty() {
                ui.vertical_centered(|ui| {
                    ui.add_space(24.0);
                    if favorites_view && self.search.is_empty() {
                        ui.label(egui::RichText::new("☆").size(40.0).weak());
                        ui.add_space(8.0);
                        ui.label(
                            egui::RichText::new("No favorites yet").strong().size(18.0),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            egui::RichText::new(
                                "Click ☆ on any application to add it here",
                            )
                            .color(theme::text_emphasis(ui.visuals())),
                        );
                    } else {
                        ui.label(
                            egui::RichText::new("No application matches")
                                .weak()
                                .italics(),
                        );
                    }
                });
                return;
            }

            egui::ScrollArea::vertical().show(ui, |ui| {
                // The Favorites view keeps the category headers too: it is
                // a slice of the All view rather than one category.
                let group_by_category = self.active_category.is_none() || favorites_view;

                // A pinned block above the category groups ("Favorites",
                // "Recently used"): rows only, no category headers.
                let pinned_block = |ui: &mut egui::Ui,
                                        title: &str,
                                        rows: &[usize],
                                        selected: &mut Option<usize>,
                                        launch_request: &mut Option<usize>,
                                        star_request: &mut Option<usize>| {
                    if rows.is_empty() {
                        return;
                    }
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(title)
                            .strong()
                            .color(theme::primary_text(ui.visuals())),
                    );
                    ui.add_space(2.0);
                    for &idx in rows {
                        let app = &cfg.apps[idx];
                        let available =
                            self.available.get(idx).copied().unwrap_or(false);
                        let cooling = self
                            .last_launch
                            .get(&idx)
                            .map(|t| now - t < LAUNCH_COOLDOWN)
                            .unwrap_or(false);
                        let highlighted = self.highlighted == Some(idx);
                        let favorite = self.favorites.contains(&app.name);
                        let is_new = app.is_new_on(&self.today);
                        let (resp, clicks) =
                            app_row(ui, app, available, cooling, highlighted, favorite, is_new);
                        if clicks.launch {
                            *launch_request = Some(idx);
                        }
                        if clicks.star {
                            *star_request = Some(idx);
                        }
                        if highlighted && self.scroll_to_highlight {
                            resp.scroll_to_me(Some(egui::Align::Center));
                        }
                        if ui.rect_contains_pointer(resp.rect) {
                            *selected = Some(idx);
                        }
                        ui.add_space(6.0);
                    }
                    ui.separator();
                };
                let mut selected = self.selected;
                pinned_block(
                    ui,
                    "★ Favorites",
                    &favorite_rows,
                    &mut selected,
                    &mut launch_request,
                    &mut star_request,
                );
                pinned_block(
                    ui,
                    "🕓 Recently used",
                    &recent_rows,
                    &mut selected,
                    &mut launch_request,
                    &mut star_request,
                );
                self.selected = selected;

                let mut last_category: Option<&str> = None;
                let mut last_section: Option<&str> = None;
                for idx in visible {
                    let app = &cfg.apps[idx];
                    // Already shown in "Favorites" / "Recently used" above —
                    // including any same-name entry the config lists in
                    // another category.
                    if favorite_names.contains(&app.name.as_str())
                        || recent_names.contains(&app.name.as_str())
                    {
                        continue;
                    }
                    if group_by_category && last_category != Some(app.category.as_str())
                    {
                        last_category = Some(app.category.as_str());
                        last_section = None;
                        let cat_name = cfg
                            .categories
                            .iter()
                            .find(|c| c.id == app.category)
                            .map(|c| c.name.as_str())
                            .unwrap_or(app.category.as_str());
                        ui.add_space(6.0);
                        ui.label(
                            egui::RichText::new(cat_name)
                                .strong()
                                .color(theme::primary_text(ui.visuals())),
                        );
                        ui.add_space(2.0);
                    }
                    if app.section.as_deref() != last_section {
                        last_section = app.section.as_deref();
                        if let Some(section) = last_section {
                            ui.add_space(4.0);
                            ui.label(
                                egui::RichText::new(section)
                                    .strong()
                                    .italics()
                                    .color(theme::text_emphasis(ui.visuals())),
                            );
                            ui.add_space(2.0);
                        }
                    }
                    let available = self.available.get(idx).copied().unwrap_or(false);
                    let cooling = self
                        .last_launch
                        .get(&idx)
                        .map(|t| now - t < LAUNCH_COOLDOWN)
                        .unwrap_or(false);
                    let highlighted = self.highlighted == Some(idx);
                    let favorite = self.favorites.contains(&app.name);
                    let is_new = app.is_new_on(&self.today);
                    let (resp, clicks) =
                        app_row(ui, app, available, cooling, highlighted, favorite, is_new);
                    if clicks.launch {
                        launch_request = Some(idx);
                    }
                    if clicks.star {
                        star_request = Some(idx);
                    }
                    if highlighted && self.scroll_to_highlight {
                        resp.scroll_to_me(Some(egui::Align::Center));
                    }
                    if ui.rect_contains_pointer(resp.rect) {
                        self.selected = Some(idx);
                    }
                    ui.add_space(6.0);
                }
            });
        });
        self.scroll_to_highlight = false;

        if versions_request {
            self.versions = Some(VersionsScan::start(&cfg.library_versions));
        }

        if let Some(idx) = star_request {
            let name = cfg.apps[idx].name.clone();
            let starred = self.favorites.toggle(&name);
            save_favorites(&self.favorites);
            self.status = Some(Ok(if starred {
                format!("★ {name} added to your favorites")
            } else {
                format!("☆ {name} removed from your favorites")
            }));
        }

        if let Some(new_cat) = clicked_category {
            let opens_prompt = new_cat
                .as_deref()
                .map(|c| locked.contains(c))
                .unwrap_or(false);
            self.active_category = new_cat;
            // A category clicked is looked at whole: what was typed in the
            // search box would go on hiding most of it.
            self.search.clear();
            self.password_input.clear();
            self.password_wrong = false;
            self.focus_password = opens_prompt;
        }
        // "Launch anyway" from the pre-launch window: relaunch, skipping the
        // profile-lock check this once.
        let launch_anyway = self.launch_anyway.take();
        if launch_anyway.is_some() {
            launch_request = launch_anyway;
        }
        if let Some(idx) = launch_request {
            let available = self.available.get(idx).copied().unwrap_or(false);
            let cooling = self
                .last_launch
                .get(&idx)
                .map(|t| now - t < LAUNCH_COOLDOWN)
                .unwrap_or(false);
            // A browser tool cannot open while the shared Firefox profile is
            // locked by a session on another machine: hold the launch back
            // and offer the fix instead of spawning a browser that only
            // shows its "already running" dialog.
            let locked_elsewhere = if available
                && !cooling
                && launch_anyway != Some(idx)
                && cfg.apps[idx].involves_browser()
            {
                firefox_remote_lock_report()
            } else {
                None
            };
            if let Some(report) = locked_elsewhere {
                let app = &cfg.apps[idx];
                self.status = Some(Err(format!(
                    "{}: your browser is already running on another machine — \
                     fix it (or launch anyway) in the report window",
                    app.name
                )));
                self.browser_window = Some(BrowserWindow {
                    kind: BrowserWindowKind::LockedBeforeLaunch,
                    app_name: app.name.clone(),
                    report,
                    blocked: Some(idx),
                });
            } else if available && !cooling {
                let app = &cfg.apps[idx];
                self.last_launch.insert(idx, now);
                let extra: &[String] =
                    if ask_advisor && advisor == Some(idx) { &advisor_args } else { &[] };
                match app.launch_with(extra) {
                    Ok((child, log)) => {
                        let verb =
                            if app.url.is_some() { "Opened" } else { "Launched" };
                        self.status = Some(Ok(format!("{verb}: {}", app.name)));
                        self.pending.push(PendingLaunch {
                            name: app.name.clone(),
                            child,
                            started: now,
                            log,
                            browserish: app.involves_browser(),
                        });
                        let entry = self
                            .recent
                            .entries
                            .entry(app.name.clone())
                            .or_insert(RecentEntry { count: 0, last_epoch: 0 });
                        entry.count += 1;
                        entry.last_epoch = epoch_now();
                        save_recent(&self.recent);
                        if let Some(db) = &cfg.usage_db {
                            let _ = record_usage(
                                PathBuf::from(db),
                                app.name.clone(),
                                app.category.clone(),
                                app.url.is_some(),
                            );
                        }
                    }
                    Err(e) => self.status = Some(Err(e)),
                }
            }
        }

        // ----------------------------------------- browser report window ---
        if let Some(win) = &self.browser_window {
            let kind = win.kind;
            let app_name = win.app_name.clone();
            let blocked = win.blocked;
            let mut open = true;
            let mut close = false;
            let (title, intro, advice) = match kind {
                BrowserWindowKind::LockedBeforeLaunch => (
                    "Browser already running elsewhere",
                    format!(
                        "{app_name} needs your web browser, but your Firefox \
                         profile is on shared storage and is locked by a \
                         session on the machine listed below — the browser \
                         would refuse to open on this machine."
                    ),
                    "Click \u{1F527} Fix browser issue to reset the profile \
                     (moves ~/.mozilla aside as ~/.mozilla.bak-<date>; Firefox \
                     then starts fresh here, nothing is killed on the other \
                     machine), then launch again. Or log into that machine \
                     and close the browser there. Launch anyway skips this \
                     check.",
                ),
                BrowserWindowKind::Scan => (
                    "Browser already running elsewhere",
                    format!(
                        "{app_name} could not open the browser: your \
                         Firefox/Chrome profile is on shared storage and is \
                         locked by a session on the machine(s) listed below."
                    ),
                    "Click \u{1F527} Fix browser issue to reset the profile \
                     (moves ~/.mozilla aside as ~/.mozilla.bak-<date>; Firefox \
                     then starts fresh here, nothing is killed on the other \
                     machines), then launch again. Or log into that machine \
                     and close the browser (and any Jupyter) there.",
                ),
            };
            let mut fix = false;
            let mut launch_anyway = false;
            egui::Window::new(title)
                .id(egui::Id::new("browser_window"))
                .open(&mut open)
                .collapsible(false)
                .resizable(true)
                .default_size([680.0, 460.0])
                .show(ctx, |ui| {
                    ui.label(egui::RichText::new(&intro).size(16.0));
                    ui.add_space(4.0);
                    ui.label(
                        egui::RichText::new(advice)
                            .size(16.0)
                            .color(theme::text_emphasis(ui.visuals())),
                    );
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if fix_browser_button(ui) {
                            fix = true;
                        }
                        if kind == BrowserWindowKind::LockedBeforeLaunch {
                            if ui
                                .add(
                                    egui::Button::new(
                                        egui::RichText::new("Launch anyway")
                                            .color(theme::TEXT_WHITE),
                                    )
                                    .fill(theme::WARNING)
                                    .corner_radius(6.0)
                                    .min_size(egui::vec2(120.0, 28.0)),
                                )
                                .on_hover_text(
                                    "Launch without fixing — the browser will \
                                     most likely refuse to open",
                                )
                                .clicked()
                            {
                                launch_anyway = true;
                            }
                        }
                        if ui
                            .add(
                                egui::Button::new("Close")
                                    .corner_radius(6.0)
                                    .min_size(egui::vec2(80.0, 28.0)),
                            )
                            .clicked()
                        {
                            close = true;
                        }
                    });
                    ui.add_space(8.0);
                    ui.separator();
                    egui::ScrollArea::both()
                        .id_salt("browser_scan_scroll")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new(
                                    self.browser_window
                                        .as_ref()
                                        .map(|w| w.report.as_str())
                                        .unwrap_or(""),
                                )
                                .monospace()
                                .size(15.0),
                            );
                        });
                });
            if fix {
                fix_clicked = true;
            }
            if launch_anyway {
                self.launch_anyway = blocked;
                close = true;
            }
            if !open || close {
                self.browser_window = None;
            }
        }
        if fix_clicked {
            self.fix_browser();
        }

        // 1 Hz keeps the config watcher, availability re-check, child reaping
        // and browser-scan polling running without mouse movement; a faster
        // cadence while a cooldown or watched launch is active.
        ctx.request_repaint_after(std::time::Duration::from_secs(1));
        if !self.pending.is_empty()
            || self.browser_scan.is_some()
            || self.last_launch.values().any(|t| now - t < LAUNCH_COOLDOWN)
        {
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        }
    }
}

fn main() -> eframe::Result<()> {
    let config_path = config_path();
    let title = load_config(&config_path, None)
        .map(|c| c.title)
        .unwrap_or_else(|_| default_title());
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([1180.0, 760.0]),
        ..Default::default()
    };
    eframe::run_native(
        &title,
        options,
        Box::new(move |cc| {
            // Saved light/dark preference, shared by all the VENUS rust
            // tools (dark when none is saved); the search bar has a toggle.
            cc.egui_ctx.set_theme(theme::load());
            cc.egui_ctx.set_zoom_factor(zoom::load());
            theme::apply(&cc.egui_ctx);
            Ok(Box::new(App::new(config_path)))
        }),
    )
}
