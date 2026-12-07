# Neutron Imaging Launcher (`rust_unified_launcher`)

One entry point for **every** imaging application: Rust GUIs, Jupyter portals,
marimo portals, and Python applications. Successor to
`portal_to_all_rust_applications`, generalized to all entry points and driven
by a config file instead of hardcoded entries.

## How it works

- `applications.toml` (in this repo) lists every application: name,
  description, category, argv command, optional preview screenshot, optional
  flags (`in_terminal`, `clear_fontconfig`, `requires_browser`, `check_path`,
  `workdir`, `tags`, `instruments`).
- The launcher renders them grouped by category with a search box, a preview
  panel, availability checks (missing targets are grayed out with the reason
  on hover), and a 5-second per-app launch cooldown.
- Commands are usually the existing `menu/start_*` or repo `launch_*.sh`
  scripts, so the launch logic stays in one place. Scripts are invoked through
  `/bin/bash` because some have no shebang line.
- An entry with `url = "https://..."` (instead of `command`) is a web link:
  it opens the page in the default browser (xdg-open / firefox, first found
  on PATH), is always shown as available, and its button reads **Open**.
- `in_terminal = true` wraps the command in gnome-terminal / konsole /
  xfce4-terminal / xterm (first found on PATH) so pixi/conda setup output
  stays visible; if none exists, the app is launched directly.
- `requires_browser = true` marks a tool that opens (or runs inside) a web
  browser: Jupyter / marimo portals, the web applications, dashboards. The
  Firefox profile lives on shared storage, so a browser running on any other
  analysis machine locks it and the launch fails with "Firefox is already
  running". For such tools the launcher reads the profile's `lock` symlink
  before launching and, when it names another machine, holds the launch back
  and pops a window with **🔧 Fix browser issue** and **Launch anyway**. The
  fix moves `~/.mozilla` aside as `~/.mozilla.bak-<date>` (the three newest
  such backups are kept) so Firefox starts here with a fresh profile; nothing
  is killed on the other machines, and no SSH access is needed. The same
  button sits in the preview panel of every browser tool, and in the report
  window shown after a browser launch fails (that report still comes from
  `list_and_fix_running_browser.sh list`, which scans the analysis machines
  over SSH). When the flag is unset the launcher guesses from the command / tags;
  `requires_browser = false` turns the check off (used for the Fix tool
  itself).
- **Instrument selector** (header, left of the logo): one button per
  `[[instrument]]` of the config (VENUS, MARS). The launcher lists the
  applications of the selected instrument only — those naming its id in
  `instruments = ["venus"]`, plus those with no `instruments` key, which are
  common to every instrument. The other applications are dropped when the
  config loads, so they are absent from the list, search, the Ask box,
  favorites and "Recently used"; a category left empty loses its sidebar
  row. The launcher always starts on the instrument of the machine
  (`hosts = ["bl10"]` matches the start of the host name: VENUS on the
  `bl10-*` machines, MARS on the `cg1d-*` ones; no match: the first
  instrument, VENUS). A click on another button lasts until the launcher is
  closed — nothing is saved, the home directory being shared by both
  beamlines.
  An unknown instrument id is reported in the status bar. An instrument's
  optional `backdrop = "/path/picture.jpg"` is painted faded behind the
  categories, the list and the preview while it is selected, as on the
  Setup screen of `rust_normalization` (same pictures, in `logos/`): the
  picture covers the area, or with `backdrop_fit = "corner"` rises whole
  from the lower right corner (for a planet on a transparent background,
  as MARS had before its beamline photo).
- A `[[category]]` with `passwords = ["word1", "word2"]` shows as 🔒 in the
  sidebar and asks for one of those passwords (case-insensitive) before
  revealing its applications; until unlocked they are hidden from the All
  view, the search results and "Recently used". The unlock lasts for the
  session. Passwords live in plain text in the config, so this is a soft
  gate against casual browsing, not a security boundary.
- A `[[category]]` with `users = ["login1", "login2"]` exists only for
  those logins (`$USER`, case-insensitive): for everyone else it is dropped
  when the config loads, together with its applications, so it never
  appears in the sidebar, the All view, search, the Ask box, favorites or
  "Recently used". The **CIS** category (support and monitoring tools) is
  reserved this way.

- **Ask box** (under the filter): type what you want to do in plain words
  ("tiff integrated images over a stack of runs") and the best-matching
  applications are listed under the box with the words that matched.
  Hover a hit to preview it, click it to reveal it in the list, launch it
  from the row or with ↑/↓ + Enter; Esc clears the question. It is a ranked
  keyword search, not an AI: every word (stemmed, stop words dropped, the
  `[ask] synonyms` groups of `applications.toml` expanded) is looked up in
  each app's name, tags, `ask_examples` and description, with name / tag /
  example hits weighing more than description hits. When a question lands
  on the wrong tool, add the user's wording to the right tool's
  `ask_examples` (a phrase that covers every word of the question gets a
  bonus), or extend a synonym group — no recompile needed.
- **Favorites**: the ☆ button on every row stars an application (★ to
  unstar). Starred apps are listed in a **★ Favorites** block at the top of
  the All view and under the **★ Favorites** entry of the sidebar, which
  keeps the category headers. The list is per user, saved by name in
  `~/.cache/unified_launcher/favorites.toml` (next to the `recent.toml`
  launch history), so it survives config edits; a starred app that sits in
  a locked category stays hidden until the category is unlocked.
- **Tutorial** (blue **? Tutorial** button, right of the filter box): a
  window of its own that walks through the portal page by page — favorites,
  recently used, the filter and its keyboard shortcuts, the Ask box, the
  preview panel, the instrument selector, the browser fix. Text only, in
  `src/tutorial.rs`: update a page there when a feature changes. The button
  is `src/tutorial_button.rs`, the same file in every VENUS rust tool that
  has a tutorial (reference copy in `rust_normalization`).
- **Feedback** (**✉ Feedback** button, left of the tutorial one): a small
  window where the user writes a few words — something that does not work,
  a missing tool, an idea — and an address to be answered at. **Send**
  mails them to the imaging team (`RECIPIENT` in `src/feedback.rs`) through
  the machine's `/usr/sbin/sendmail`, with the user name, the machine and
  the time; the “Sent, thank you” window then closes by itself after a few
  seconds. Nothing is logged or kept by the portal. The window is modal:
  while it shows, the portal behind is dimmed and takes no click or key, so
  no application can be launched.
- A top-level `usage_db = "/dir"` records every successful launch as one
  JSON line in `<usage_db>/records/<user>.jsonl` (epoch, local time, user,
  full name, application, category, host, command/url). Best effort on a background
  thread; the **Portal Usage Monitor** (`portal_usage_monitor`, restricted
  category) merges those files and shows the log and per-application bar
  chart. Remove the key to stop recording.

## Adding / editing an application

Edit `applications.toml`, then press **Reload config** in the running
launcher. No recompile needed. Drop a screenshot anywhere (e.g. `previews/`)
and point `preview` at it to populate the right-hand panel.

## Config resolution

1. First CLI argument
2. `$UNIFIED_LAUNCHER_CONFIG`
3. `/SNS/VENUS/shared/software/git/rust_unified_launcher/applications.toml`

## Build & deploy

```bash
cargo build --release
cp target/release/rust_unified_launcher /SNS/VENUS/shared/software/bin/
chmod 775 /SNS/VENUS/shared/software/bin/rust_unified_launcher
```

Or just use `./launch_unified_launcher.sh`, which rebuilds when sources
changed and then execs the binary (this is what the menu entry calls).

Menu entry: `/SNS/VENUS/shared/software/menu/start_application_launcher`.
