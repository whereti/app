//! The search window (PLAN.md §10.4–10.8): type, see results, open.
//!
//! Almost everything is painted by hand from the palette in `theme.rs`, so
//! the window looks the same on every PC and follows the Windows accent colour.

use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{
    self, text::LayoutJob, Align, Align2, Color32, CornerRadius, FontFamily, FontId, Frame, Key, Margin,
    Modifiers, Pos2, Rect, Sense, Stroke, TextFormat, Theme, Vec2, ViewportCommand,
};
use whereti_ipc::{Row, Sort, StatusReply};

use crate::file_icons::FileIcons;
use crate::i18n::tr;
use crate::{trf, trn};
use crate::icons::{self, Icon};
use crate::preview::Preview;
use crate::searcher::{Job, Searcher, Update};
use crate::settings::SettingsState;
use crate::shell;
use crate::theme::{self, Palette};
use crate::tray::{Requests, Tray, PREFERRED_HOTKEY};

const ROW_HEIGHT: f32 = 52.0;
/// Content results have a third line: the snippet.
const CONTENT_ROW_HEIGHT: f32 = 72.0;
const RESULT_LIMIT: u32 = 500;
/// How long typing must stop before a word that looks like a wrong command
/// is pointed out.
const PROBLEM_DELAY: Duration = Duration::from_millis(800);
const STATUS_EVERY: Duration = Duration::from_secs(2);
/// How long a message stays at the bottom.
const MESSAGE_FOR: Duration = Duration::from_secs(8);
/// While indexing, the status is asked for this often even with the window
/// hidden, for the tray icon's progress. Once ready: never while hidden.
const STATUS_HIDDEN_EVERY: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Filter {
    All,
    Documents,
    Images,
    Audio,
    Video,
    Folders,
}

impl Filter {
    const ALL: [Filter; 6] = [Filter::All, Filter::Documents, Filter::Images, Filter::Audio, Filter::Video, Filter::Folders];

    fn label(self) -> &'static str {
        match self {
            Filter::All => tr("All"),
            Filter::Documents => tr("Documents"),
            Filter::Images => tr("Images"),
            Filter::Audio => tr("Audio"),
            Filter::Video => tr("Video"),
            Filter::Folders => tr("Folders"),
        }
    }

    /// The same query syntax a power user would type (PLAN.md §10.5).
    fn clause(self) -> String {
        use whereti_query::kinds::{ext_clause, Category};
        match self {
            Filter::All => String::new(),
            Filter::Documents => ext_clause(Category::Document),
            Filter::Images => ext_clause(Category::Picture),
            Filter::Audio => ext_clause(Category::Audio),
            Filter::Video => ext_clause(Category::Video),
            Filter::Folders => "folder:".into(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Page {
    Search,
    Settings,
    /// First start: what whereti is doing while the index is built.
    Welcome,
}

/// What the service (or the thread talking to it) says in English and the
/// user may read, in the app's language. Other texts stay as they come.
fn service_text(msg: &str) -> String {
    let known = [
        whereti_i18n::tr_both("only an administrator of this PC can change this setting"),
        whereti_i18n::tr_both("too many connections to the whereti service from this account"),
        whereti_i18n::tr_both("service not running"),
        whereti_i18n::tr_both("connection to the service was lost"),
        // warnings under the results
        whereti_i18n::tr_both("content: and loc: cannot be negated (!) or be one of several choices with other kinds of words; that part of the search is not applied"),
        whereti_i18n::tr_both("dupe: compares files by name, size and content; content: and loc: are not applied to it"),
        whereti_i18n::tr_both("the search is too long; use fewer words or conditions"),
        whereti_i18n::tr_both("not every set of same-size files was compared yet; search again to go on, or narrow it (size:, ext:, path:)"),
    ];
    known.iter().fold(msg.to_string(), |text, (en, local)| text.replace(en, local))
}

/// Chinese, Japanese or Korean letters: the fonts for them are loaded then.
pub(crate) fn has_cjk(s: &str) -> bool {
    s.chars().any(|c| matches!(c as u32, 0x1100..=0x11FF | 0x2E80..=0x9FFF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF | 0xFF00..=0xFFEF | 0x20000..=0x3FFFF))
}

pub struct WheretiApp {
    pub(crate) query: String,
    filter: Filter,
    pub(crate) searcher: Searcher,
    generation: u64,
    rows: Vec<Row>,
    /// The search `rows` came from: while it is older than `generation`,
    /// the rows on screen are not what the box says any more.
    rows_generation: u64,
    /// Enter (or Ctrl+Enter: `true`) pressed before the results of the
    /// search typed came, and that search's generation: done when they come.
    pending_open: Option<(bool, u64)>,
    /// Network files being opened (the NAS may take a while): not opened
    /// a second time meanwhile.
    opening: std::collections::HashSet<String>,
    total: u64,
    /// `rows[content_start..]` were found in file contents (not by name).
    content_start: Option<usize>,
    /// `rows[close_start..]` (up to `content_start`) are close matches: a
    /// word of the query one letter off.
    close_start: Option<usize>,
    /// `rows[network_start..]` (up to `content_start`) are in the network folders.
    network_start: Option<usize>,
    /// `rows[meaning_start..]` are close in meaning to the query (after the
    /// content results).
    meaning_start: Option<usize>,
    /// `dupe:`: each set of identical files in `rows`, as (start, length).
    dupe_sets: Vec<(usize, usize)>,
    /// What the service read from the previewed file (asked, answer).
    file_info: (Option<String>, Option<(String, whereti_ipc::FileInfo)>),
    /// The rename box (F2), while it is open.
    renaming: Option<Renaming>,
    /// The Up arrow brought back this past search (index in history::list).
    history_pos: Option<usize>,
    /// The user moved in the list (arrows, Page keys, a click) since the
    /// last edit of the search text: Delete then acts on the selected file.
    list_moved: bool,
    /// The search text was edited since the window last came up: Delete in
    /// a box emptied that way is not for the first file of the list.
    typed_since_shown: bool,
    /// A file on a drive without a Recycle Bin, waiting for "Delete
    /// permanently?".
    confirm_delete: Option<Vec<String>>,
    /// PageUp/PageDown in the Images grid: tiles on one screen.
    grid_page: usize,
    /// Called from an Open/Save window: Enter moves it to the result's folder.
    file_dialog: Option<crate::win::FileDialog>,
    /// The rename box just closed: focus the search field next frame (while
    /// the box is still drawn, egui keeps focus inside it).
    refocus_after_rename: bool,
    /// Content result -> the other files with exactly the same content.
    copies: std::collections::HashMap<String, Vec<String>>,
    /// A content search for the current query is on its way.
    content_pending: bool,
    round_trip: Duration,
    warnings: Vec<String>,
    /// When the search text last changed: a word that looks like a wrong
    /// command is pointed out only once typing stops (`PROBLEM_DELAY`), not
    /// at every letter of `dm:tod…`.
    typed_at: Instant,
    /// How the results of a typed search are ordered (the menu above them).
    order: Sort,
    /// The folders' list for "nothing found" was asked for once.
    config_asked: bool,
    recent_mode: bool,
    selected: usize,
    /// Several results chosen together (Shift+arrows, Ctrl+click,
    /// Shift+click), `selected` among them; empty when it is alone.
    picked: std::collections::BTreeSet<usize>,
    /// Where a range chosen with Shift starts.
    anchor: usize,
    scroll_to_selected: bool,
    scroll_offset: f32,
    view_height: f32,
    /// Where the selected row was last drawn: the menu opened from the
    /// keyboard comes up there.
    selected_rect: Option<Rect>,
    /// Files the Explorer menu was opened for, looked at again a few times:
    /// Delete or Move there takes the row off the list (path, when, tries left).
    menu_check: Option<(Vec<String>, Instant, u8)>,
    /// "Start it" was pressed: Windows asks, or the service is starting.
    starting_service: bool,
    pub(crate) status: Option<StatusReply>,
    /// Content indexing speed, for "~3 min left".
    eta: Eta,
    /// Progress shown on the tray icon, in 5 % steps (`None` = plain icon).
    tray_progress: Option<u8>,
    pub(crate) offline: Option<String>,
    last_status_ask: Instant,
    pub(crate) message: Option<(String, Instant)>,
    pub(crate) focus_search: bool,
    search_id: Option<egui::Id>,
    visible: bool,
    minimized: bool,
    /// The window was maximized last time: again when it is first shown.
    maximize: bool,
    quitting: bool,
    tz: i32,
    pub(crate) accent: Color32,
    styled_theme: Option<Theme>,
    pub(crate) hwnd: Option<windows::Win32::Foundation::HWND>,
    /// Started with --hidden and not yet put away: eframe shows the window
    /// after its first frame whatever it was created as, so it is cloaked
    /// until hidden again (see `keep_hidden_at_start`).
    hide_at_start: bool,
    start_frames: u32,
    start_shown: bool,
    pub(crate) page: Page,
    pub(crate) settings: SettingsState,
    pub(crate) requests: Arc<Requests>,
    pub(crate) tray: Option<Tray>,
    preview: Preview,
    /// Explorer's own file icons, cached per type.
    pub(crate) file_icons: FileIcons,
    /// Picture thumbnails for the Images grid.
    thumbs: crate::thumbs::Thumbs,
    /// Tiles per line in the Images grid, as last drawn (for the arrow keys).
    grid_cols: usize,
    /// The grid's sections as drawn: (first row, end row).
    grid_segs: Vec<(usize, usize)>,
    /// Text excerpts under content results.
    snippets: crate::snippets::Snippets,
    /// The CJK fonts are loaded (see `setup_fonts`).
    cjk_fonts: bool,
    /// The once-a-day update check (update.rs).
    pub(crate) updater: crate::update::Updater,
    /// Apps, Settings pages and Control Panel items (launch.rs).
    launch: crate::launch::Launch,
    last_launch_refresh: Instant,
    /// Shown above the files: `rows[..launch_items.len()]` are these.
    launch_items: Vec<crate::launch::Item>,
    /// Matches for the search in flight, shown when its results arrive.
    pending_launch: Vec<crate::launch::Item>,
    /// "Search the documents not indexed yet", for the current search.
    scan: Option<Scan>,
    /// The "?" panel of search commands is open (F1).
    help_open: bool,
    /// Where the search field is, to place the "?" panel under it.
    search_rect: Rect,
    /// File actions on network files, done off this thread.
    background: Background,
}

impl WheretiApp {
    pub fn new(ctx: &egui::Context, requests: Arc<Requests>, tray: Option<Tray>, visible: bool) -> Self {
        let wake_ctx = ctx.clone();
        let searcher = Searcher::start(move || wake_ctx.request_repaint());
        {
            let ctx = ctx.clone();
            crate::network::start(move || ctx.request_repaint());
        }
        let settings = SettingsState::load();
        // hidden in the tray, the day's update check still goes out
        crate::update::wake_when_due(ctx.clone(), settings.updates);
        let wake_ctx = ctx.clone();
        let preview = Preview::start(settings.preview, move || wake_ctx.request_repaint());
        let accent = theme::system_accent();
        theme::apply(ctx, accent);
        let mut app = WheretiApp {
            query: String::new(),
            filter: Filter::All,
            searcher,
            generation: 0,
            rows: Vec::new(),
            rows_generation: 0,
            pending_open: None,
            opening: std::collections::HashSet::new(),
            total: 0,
            content_start: None,
            close_start: None,
            network_start: None,
            meaning_start: None,
            dupe_sets: Vec::new(),
            list_moved: false,
            typed_since_shown: false,
            confirm_delete: None,
            grid_page: 1,
            renaming: None,
            file_info: (None, None),
            history_pos: None,
            file_dialog: None,
            refocus_after_rename: false,
            copies: Default::default(),
            content_pending: false,
            round_trip: Duration::ZERO,
            warnings: Vec::new(),
            typed_at: Instant::now(),
            order: Sort::Relevance,
            config_asked: false,
            recent_mode: true,
            selected: 0,
            picked: Default::default(),
            anchor: 0,
            scroll_to_selected: false,
            scroll_offset: 0.0,
            selected_rect: None,
            menu_check: None,
            starting_service: false,
            view_height: 0.0,
            status: None,
            eta: Eta::default(),
            tray_progress: None,
            offline: None,
            last_status_ask: Instant::now() - STATUS_EVERY,
            message: None,
            focus_search: visible,
            search_id: None,
            visible,
            minimized: false,
            maximize: false,
            hide_at_start: !visible,
            start_frames: 0,
            start_shown: false,
            quitting: false,
            tz: shell::tz_offset(),
            accent,
            styled_theme: None,
            hwnd: None,
            page: Page::Search,
            settings,
            requests,
            tray,
            preview,
            file_icons: FileIcons::new(),
            thumbs: crate::thumbs::Thumbs::new(ctx.clone()),
            grid_cols: 1,
            grid_segs: Vec::new(),
            cjk_fonts: false,
            updater: crate::update::Updater::new(),
            launch: crate::launch::Launch::new(ctx),
            last_launch_refresh: Instant::now(),
            launch_items: Vec::new(),
            pending_launch: Vec::new(),
            scan: None,
            help_open: false,
            search_rect: Rect::NOTHING,
            background: Background::new(ctx),
            snippets: {
                let wake_ctx = ctx.clone();
                crate::snippets::Snippets::start(move || wake_ctx.request_repaint())
            },
        };
        app.settings.apply_theme(ctx);
        // First start (or right after the installer): the welcome page
        if !app.settings.welcomed || std::env::args().any(|a| a == "--welcome") {
            app.page = Page::Welcome;
        }
        // and whereti starts with Windows unless the user turns it off: turned
        // on the very first time only, never again once the user chose
        if !app.settings.autostart_offered {
            app.settings.autostart_offered = true;
            if !app.settings.autostart && shell::set_autostart(true).is_ok() {
                app.settings.autostart = true;
            }
            app.settings.save();
        }
        match app.tray.as_ref().map(|t| t.hotkey.clone()) {
            // Said once: the shortcut actually used is then remembered.
            Some(Some(k)) if k != PREFERRED_HOTKEY && app.settings.hotkey.is_none() => {
                app.flash(trf!("{PREFERRED_HOTKEY} is used by another app, so the shortcut is {k}", PREFERRED_HOTKEY, k));
                app.settings.hotkey = Some(k.to_string());
                app.settings.save();
            }
            Some(None) => app.flash(tr("No shortcut is free; open whereti from its tray icon")),
            _ => {}
        }
        app.run_search();
        app
    }

    pub(crate) fn content_eta(&self, c: &whereti_ipc::ContentStatus) -> Option<Duration> {
        self.eta.left(c)
    }

    pub(crate) fn hotkey_label(&self) -> Option<String> {
        self.tray.as_ref().and_then(|t| t.hotkey.clone())
    }

    /// What is sent: the typed text plus the filter, or "recent files" when
    /// there is nothing to search for.
    fn effective_query(&self) -> (String, Sort, bool) {
        let q = self.query.trim();
        if q.is_empty() && self.filter == Filter::All {
            // answered locally from Windows' list of opened files (see recent.rs)
            return (String::new(), Sort::Modified, true);
        }
        if q.is_empty() {
            // only a filter: the newest of the user's own files of that kind
            return (format!("{} mine:", self.filter.clause()), Sort::Modified, false);
        }
        (format!("{q} {}", self.filter.clause()), self.order, false)
    }

    /// Words of the search that look like commands and were searched as
    /// text (`ora:12`, `size:mare`), said in the app's language; nothing
    /// while the user is still typing.
    fn query_problems(&self, ctx: &egui::Context) -> Vec<String> {
        let waited = self.typed_at.elapsed();
        if waited < PROBLEM_DELAY {
            ctx.request_repaint_after(PROBLEM_DELAY - waited);
            return Vec::new();
        }
        whereti_query::problems(&self.query)
            .into_iter()
            .map(|p| match p {
                whereti_query::Problem::Unknown { name } => {
                    trf!("whereti has no {name}: command, so it was searched as text. F1 lists the commands.", name)
                }
                whereti_query::Problem::BadValue { name, value } => {
                    trf!("{name}: does not take “{value}”, so it was searched as text. F1 shows examples.", name, value)
                }
            })
            .collect()
    }

    /// The folders whose text files are read, by their last name
    /// ("Desktop, Documents, Downloads"), once Settings told us.
    fn content_places(&self) -> Option<String> {
        let folders = &self.settings.config.as_ref()?.content_folders;
        let mut names: Vec<&str> = Vec::new();
        for f in folders {
            let name = f.trim_end_matches('\\').rsplit('\\').next().unwrap_or(f);
            if !name.is_empty() && !names.iter().any(|n| n.eq_ignore_ascii_case(name)) {
                names.push(name);
            }
        }
        (!names.is_empty()).then(|| names.join(", "))
    }

    /// Goes to the search page and searches `query`.
    pub(crate) fn search_for(&mut self, query: &str) {
        self.query = query.to_string();
        self.filter = Filter::All;
        self.history_pos = None;
        self.page = Page::Search;
        self.focus_search = true;
        self.run_search();
    }

    pub(crate) fn run_search(&mut self) {
        self.generation += 1;
        self.typed_at = Instant::now();
        let (query, sort, recent) = self.effective_query();
        self.recent_mode = recent;
        self.pending_launch =
            if recent || self.filter != Filter::All { Vec::new() } else { self.launch.search(&self.query) };
        self.scan = None; // a new search: offer it again, from the start
        // dupe: compares files; their text is not the question
        let dupes = self.query.split_whitespace().any(|w| matches!(w.to_ascii_lowercase().as_str(), "dupe:" | "dupes:" | "duplicate:" | "duplicates:"));
        let content = !recent && !dupes && !highlight_needles(&self.query).is_empty();
        self.content_pending = content;
        let meaning = content && self.status.as_ref().is_some_and(|s| s.content.meaning == "on");
        self.searcher.search(Job { generation: self.generation, query, sort, limit: RESULT_LIMIT, content, recent, meaning, away: self.settings.away_files });
    }

    pub(crate) fn flash(&mut self, msg: impl Into<String>) {
        self.message = Some((msg.into(), Instant::now()));
    }

    /// A --hidden start: cloak the window before eframe shows it, hide it,
    /// and uncloak it once hidden, so it never appears.
    fn keep_hidden_at_start(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        if !self.hide_at_start {
            return;
        }
        let Some(hwnd) = self.hwnd.or_else(|| crate::win::hwnd(frame)) else {
            ctx.request_repaint();
            return;
        };
        crate::win::cloak(hwnd, true);
        self.start_frames += 1;
        if crate::win::is_shown(hwnd) {
            self.start_shown = true;
            ctx.send_viewport_cmd(ViewportCommand::Visible(false));
            ctx.request_repaint();
        } else if self.start_shown || self.start_frames > 30 {
            // shown once by eframe and hidden again (or it never showed it)
            crate::win::cloak(hwnd, false);
            self.hide_at_start = false;
        } else {
            ctx.request_repaint();
        }
    }

    /// The message at the bottom, while it is shown.
    fn shown_message(&self) -> Option<&str> {
        self.message.as_ref().filter(|(_, at)| at.elapsed() < MESSAGE_FOR).map(|(m, _)| m.as_str())
    }

    fn show(&mut self, ctx: &egui::Context) {
        // the clocks may have moved (summer time, travel) while it sat in the tray
        self.tz = shell::tz_offset();
        // and the Windows accent colour may have been changed
        let accent = theme::system_accent();
        if accent != self.accent {
            self.accent = accent;
            theme::apply(ctx, accent);
        }
        if self.hide_at_start {
            self.hide_at_start = false;
            if let Some(hwnd) = self.hwnd {
                crate::win::cloak(hwnd, false);
            }
        }
        ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
        if std::mem::take(&mut self.maximize) {
            ctx.send_viewport_cmd(ViewportCommand::Maximized(true));
        }
        ctx.send_viewport_cmd(ViewportCommand::Focus);
        self.visible = true;
        self.focus_search = true;
        self.typed_since_shown = false;
        // the welcome page of a start in the tray waits to be seen
        if self.page != Page::Welcome {
            self.page = Page::Search;
        }
        // apps installed meanwhile
        if self.last_launch_refresh.elapsed() > Duration::from_secs(10 * 60) {
            self.last_launch_refresh = Instant::now();
            self.launch.refresh();
        }
        self.run_search(); // fresh results every time the window appears
    }

    /// Over the recent files: the last searches, one click each. `true`
    /// when one was clicked (it is searched; the list is drawn next frame).
    fn past_searches(&mut self, ui: &mut egui::Ui, p: &Palette) -> bool {
        let past = crate::history::list();
        if past.is_empty() {
            return false;
        }
        ui.horizontal(|ui| {
            ui.add_space(12.0);
            ui.label(egui::RichText::new(tr("SEARCHES")).size(11.0).color(p.text3).family(semibold()));
        });
        ui.add_space(6.0);
        let (mut picked, mut removed) = (None, None);
        ui.horizontal(|ui| {
            ui.add_space(8.0);
            ui.spacing_mut().item_spacing.x = 6.0;
            for q in past.iter().take(8) {
                let shown: String = if q.chars().count() > 32 { q.chars().take(31).chain(['…']).collect() } else { q.clone() };
                // only whole chips: stop where the next would not fit
                let width = ui.painter().layout_no_wrap(shown.clone(), FontId::new(13.0, medium()), p.text2).size().x + 44.0;
                if width > ui.available_width() {
                    break;
                }
                match past_chip(ui, p, &shown, q) {
                    Some(true) => picked = Some(q.clone()),
                    Some(false) => removed = Some(q.clone()),
                    None => {}
                }
            }
        });
        ui.add_space(14.0);
        if let Some(q) = removed {
            crate::history::remove(&q);
            self.focus_search = true;
        }
        let Some(q) = picked else { return false };
        self.query = q;
        self.history_pos = None;
        self.run_search();
        self.focus_search = true;
        true
    }

    /// The search on screen was used: remember it (history.rs).
    fn remember_search(&self) {
        if !self.recent_mode && !self.rows.is_empty() {
            crate::history::record(&self.query);
        }
    }

    /// Up at the top of the list, in an empty box or on a search it brought
    /// back: the search before.
    fn recall_older(&mut self, ctx: &egui::Context) {
        let past = crate::history::list();
        let next = self.history_pos.map_or(0, |p| p + 1);
        let Some(q) = past.get(next) else { return };
        self.history_pos = Some(next);
        self.query = q.clone();
        self.run_search();
        // the cursor at the end, ready to add a word
        if let Some(id) = self.search_id {
            let mut state = egui::text_edit::TextEditState::load(ctx, id).unwrap_or_default();
            let end = egui::text::CCursor::new(self.query.chars().count());
            state.cursor.set_char_range(Some(egui::text::CCursorRange::one(end)));
            state.store(ctx, id);
        }
        self.focus_search = true;
    }

    fn hide(&mut self, ctx: &egui::Context) {
        self.remember_search();
        self.remember_place();
        self.file_dialog = None;
        self.pending_open = None;
        // the window closed on the welcome page: it was seen
        if self.page == Page::Welcome {
            crate::welcome::seen(self);
            self.page = Page::Search;
        }
        // a new shortcut being typed: the one in use works again (hidden,
        // the window could not be brought back without it)
        if self.settings.recording {
            crate::settings::stop_recording(self);
        }
        // thumbnails are memory: made again when the grid is shown again
        self.thumbs.clear();
        self.file_icons.trim();
        ctx.send_viewport_cmd(ViewportCommand::Visible(false));
        self.visible = false;
        // A focused text field blinks its cursor, which wakes the app twice a
        // second even while hidden. No focus while hidden: no wakeups.
        if let Some(id) = self.search_id {
            ctx.memory_mut(|m| m.surrender_focus(id));
        }
    }

    fn apply_updates(&mut self) {
        let mut rerun = false;
        for u in self.searcher.updates().collect::<Vec<_>>() {
            match u {
                Update::Results { generation, reply, round_trip } => {
                    if generation != self.generation {
                        continue; // an older search; a newer one is on its way
                    }
                    self.offline = None;
                    let launch = std::mem::take(&mut self.pending_launch);
                    let mut rows: Vec<Row> = launch
                        .iter()
                        .map(|it| Row { path: it.target.clone(), is_dir: false, size: 0, modified: 0, flags: 0 })
                        .collect();
                    let close = reply.close as usize;
                    // sets of identical files: (start, length) each, with a header
                    self.dupe_sets.clear();
                    let mut at = rows.len();
                    for &n in &reply.groups {
                        self.dupe_sets.push((at, n as usize));
                        at += n as usize;
                    }
                    rows.extend(reply.rows);
                    // the close matches are the last rows of the reply (before
                    // the network rows, which come in their own update)
                    self.close_start = (close > 0).then(|| rows.len() - close.min(rows.len()));
                    self.network_start = None;
                    self.list_moved = false;
                    self.launch_items = launch;
                    self.rows = rows;
                    self.rows_generation = generation;
                    self.total = reply.total;
                    self.content_start = None;
                    self.meaning_start = None;
                    self.copies.clear();
                    self.round_trip = round_trip;
                    self.warnings = reply.warnings.iter().map(|w| service_text(w)).collect();
                    self.selected = 0;
                    self.picked.clear();
                    self.anchor = 0;
                    self.scroll_offset = 0.0;
                    self.scroll_to_selected = true;
                }
                Update::Content { generation, reply } => {
                    if generation != self.generation {
                        continue;
                    }
                    self.content_pending = false;
                    let named: std::collections::HashSet<String> = self.rows.iter().map(|r| r.path.clone()).collect();
                    let mut copies = reply.copies.into_iter();
                    let mut extra = Vec::new();
                    for r in reply.rows {
                        let others = copies.next().unwrap_or_default();
                        if named.contains(&r.path) {
                            continue;
                        }
                        if !others.is_empty() {
                            self.copies.insert(r.path.clone(), others);
                        }
                        extra.push(r);
                    }
                    sort_rows(&mut extra, self.order);
                    if !extra.is_empty() {
                        self.content_start = Some(self.rows.len());
                        self.rows.extend(extra);
                    }
                }
                Update::FileInfo { path, info } => self.file_info.1 = Some((path, info)),
                Update::Network { generation, rows } => {
                    if generation != self.generation {
                        continue;
                    }
                    let shown: std::collections::HashSet<String> = self.rows.iter().map(|r| r.path.to_lowercase()).collect();
                    let mut extra: Vec<Row> = rows.into_iter().filter(|r| !shown.contains(&r.path.to_lowercase())).collect();
                    sort_rows(&mut extra, self.order);
                    if !extra.is_empty() {
                        // after the names (and their close matches), before what came from contents
                        let at = self.content_start.unwrap_or(self.rows.len());
                        let n = extra.len();
                        self.rows.splice(at..at, extra);
                        self.network_start = Some(at);
                        // the selection stays on the same file
                        if self.selected >= at && self.selected + n < self.rows.len() {
                            self.selected += n;
                        }
                        self.shift_picked(at, n);
                        for s in [&mut self.content_start, &mut self.meaning_start].into_iter().flatten() {
                            *s += n;
                        }
                    }
                }
                Update::Meaning { generation, reply } => {
                    if generation != self.generation {
                        continue;
                    }
                    let shown: std::collections::HashSet<String> = self.rows.iter().map(|r| r.path.to_lowercase()).collect();
                    let extra: Vec<Row> = reply.rows.into_iter().filter(|r| !shown.contains(&r.path.to_lowercase())).collect();
                    if !extra.is_empty() {
                        self.meaning_start = Some(self.rows.len());
                        // drawn like the content results (with the start of their text)
                        if self.content_start.is_none() {
                            self.content_start = Some(self.rows.len());
                        }
                        self.rows.extend(extra);
                    }
                }
                Update::Scan { generation, reply } => {
                    let Some(scan) = self.scan.as_mut().filter(|s| s.generation == generation && s.running) else { continue };
                    scan.looked = reply.next;
                    scan.total = reply.total;
                    scan.found += reply.rows.len() as u64;
                    if reply.done {
                        scan.running = false;
                    } else {
                        self.searcher.scan(crate::searcher::ScanJob {
                            generation,
                            query: scan.query.clone(),
                            skip: reply.next,
                        });
                    }
                    let known: std::collections::HashSet<String> = self.rows.iter().map(|r| r.path.clone()).collect();
                    let extra: Vec<Row> = reply.rows.into_iter().filter(|r| !known.contains(&r.path)).collect();
                    if !extra.is_empty() {
                        // with the content results, before those close in meaning
                        let at = self.meaning_start.unwrap_or(self.rows.len());
                        if self.content_start.is_none() {
                            self.content_start = Some(at);
                        }
                        let n = extra.len();
                        self.rows.splice(at..at, extra);
                        if let Some(m) = self.meaning_start.as_mut() {
                            *m += n;
                        }
                        // the selection stays on the same file (Enter or Delete
                        // must not land on another one)
                        if self.selected >= at && self.selected + n < self.rows.len() {
                            self.selected += n;
                        }
                        self.shift_picked(at, n);
                    }
                }
                Update::Status(s) => {
                    // back after being away: what was typed meanwhile was lost
                    if self.offline.take().is_some() {
                        rerun = true;
                    }
                    self.eta.sample(&s.content);
                    let eta = self.eta.left(&s.content);
                    let progress = indexing_fraction(&s).map(|f| ((f * 20.0).floor() as u8).min(19) * 5);
                    if let Some(t) = &self.tray {
                        if progress != self.tray_progress {
                            let _ = t.icon.set_icon(Some(crate::tray::icon_with_progress(progress)));
                            self.tray_progress = progress;
                        }
                        let mut tip = trn!("whereti: {n} file · {state}|whereti: {n} files · {state}", s.entries, state = state_ro(&s.state));
                        if content_active(&s.content) {
                            tip.push_str(&trf!("\nContents: {progress}", progress = content_progress(&s.content, eta)));
                        }
                        let _ = t.icon.set_tooltip(Some(tip));
                    }
                    crate::away::set_drives(&s.drives);
                    self.status = Some(s);
                }
                Update::Config(c) => self.settings.on_config(c),
                Update::Done(msg) => self.flash(service_text(&msg)),
                Update::Offline(msg) => {
                    self.offline = Some(service_text(&msg));
                    // the preview's details were not answered: ask again later
                    self.file_info.0 = None;
                }
            }
        }
        if rerun {
            self.run_search();
        }
    }

    /// Chinese, Japanese or Korean letters in what is shown (the search, the
    /// results, the names of apps, the preview, the snippets): the fonts
    /// for them, once.
    fn load_cjk_fonts(&mut self, ctx: &egui::Context) {
        if self.cjk_fonts {
            return;
        }
        let wanted = has_cjk(&self.query)
            || self.rows.iter().any(|r| has_cjk(&r.path))
            || self.launch_items.iter().any(|it| has_cjk(&it.name))
            || self.preview.saw_cjk
            || self.snippets.saw_cjk;
        if wanted {
            self.cjk_fonts = true;
            crate::setup_fonts(ctx, true);
            // the new fonts are used from the next frame
            ctx.request_repaint();
        }
    }

    /// Row `i` is an app, a Settings page or a Control Panel item.
    fn is_launch(&self, i: usize) -> bool {
        i < self.launch_items.len()
    }

    fn open_selected(&mut self, ctx: &egui::Context, reveal: bool) {
        let Some(row) = self.rows.get(self.selected) else { return };
        let path = row.path.clone();
        if crate::away::is_away_path(&path) {
            self.flash(crate::away::connect_first(&path));
            return;
        }
        let launch = self.is_launch(self.selected);
        if !self.picked.is_empty() && !reveal && self.file_dialog.is_none() {
            self.open_picked(ctx);
            return;
        }
        // called from an Open/Save window: Enter takes that window to the folder
        if !launch && !reveal && self.file_dialog.is_some() {
            let folder = if row.is_dir { path.clone() } else { path.rsplit_once('\\').map_or(path.clone(), |(f, _)| f.to_string()) };
            let folder = if folder.ends_with(':') { format!("{folder}\\") } else { folder };
            let dialog = self.file_dialog.take();
            self.hide(ctx);
            if let Some(d) = dialog {
                if let Err(e) = crate::win::jump(&d, &folder) {
                    self.show(ctx);
                    let msg = match e.as_str() {
                        "closed" => tr("That Open or Save window was closed meanwhile.").to_string(),
                        "refused" => tr("That window did not accept the folder (an app running as administrator does not take it from whereti).").to_string(),
                        "no address bar" => tr("whereti could not reach that window's address bar. Click into the window and try again.").to_string(),
                        other => other.to_string(),
                    };
                    self.flash(msg);
                    // still there: Enter tries again
                    if e != "closed" {
                        self.file_dialog = Some(d);
                    }
                }
            }
            return;
        }
        let result = if launch {
            crate::launch::open(&path)
        } else if reveal {
            shell::reveal(&path)
        } else if crate::win::is_network_path(&path) {
            // a NAS asleep can take a while to answer: opened off this
            // thread, and the window goes once it is open
            if !self.opening.insert(path.clone()) {
                return; // already on its way (a second Enter or double-click)
            }
            let generation = self.generation;
            let job_path = path.clone();
            if !self.background.run(move || {
                let result = shell::open_and_wait(&job_path);
                Finished::Opened { path: job_path, generation, result }
            }) {
                self.opening.remove(&path);
                return;
            }
            self.flash(tr("Opening…"));
            return;
        } else {
            shell::open(&path)
        };
        match result {
            Ok(()) => {
                if !launch {
                    crate::usage::record(&path);
                }
                self.hide(ctx)
            }
            Err(e) => self.flash(e),
        }
    }

    /// Enter on several results: each opens.
    fn open_picked(&mut self, ctx: &egui::Context) {
        /// More at once is a slip of the hand, and dozens of programs starting.
        const MOST: usize = 15;
        let paths = self.chosen_paths();
        if paths.len() > MOST {
            self.flash(trn!("At most {n} file opens at once|At most {n} files open at once", MOST));
            return;
        }
        if let Some(away) = paths.iter().find(|p| crate::away::is_away_path(p)) {
            self.flash(crate::away::connect_first(away));
            return;
        }
        let mut failed = None;
        for path in paths {
            if crate::win::is_network_path(&path) {
                let generation = self.generation;
                self.background.run(move || {
                    let result = shell::open_and_wait(&path);
                    Finished::Opened { path, generation, result }
                });
                continue;
            }
            match shell::open(&path) {
                Ok(()) => crate::usage::record(&path),
                Err(e) => failed = Some(e),
            }
        }
        match failed {
            Some(e) => self.flash(e),
            None => self.hide(ctx),
        }
    }

    /// Where the window is, for the next start. Kept while it is an ordinary
    /// window; maximized is remembered beside that.
    fn remember_place(&mut self) {
        let Some(place) = self.hwnd.and_then(|h| crate::win::place(h, self.settings.window)) else { return };
        if self.settings.window != Some(place) {
            self.settings.window = Some(place);
            self.settings.save();
        }
    }

    fn handle_keys(&mut self, ctx: &egui::Context) {
        // Settings is listening for a new shortcut: every key goes there.
        if self.settings.recording {
            if self.page == Page::Settings && self.settings.section == crate::settings::Section::General {
                return;
            }
            crate::settings::stop_recording(self);
        }
        // the rename box and the delete question take the keys while open
        if self.renaming.is_some() || self.confirm_delete.is_some() {
            return;
        }
        let page = if self.grid_view() { self.grid_page.max(1) } else { ((self.view_height / ROW_HEIGHT) as usize).max(1) };
        let search_page = self.page == Page::Search;
        let f1 = ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F1));
        if f1 {
            self.help_open = !self.help_open;
        }
        if self.help_open && ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
            self.help_open = false;
            return;
        }
        // the list's keys are the list's only on its page: in Settings, Enter
        // presses the button in focus and the arrows move between them
        let settings_page = self.page == Page::Settings;
        let (down, up, pg_down, pg_up, ctrl_enter, enter, copy, esc, settings, menu, tab) = ctx.input_mut(|i| {
            (
                search_page && i.consume_key(Modifiers::NONE, Key::ArrowDown),
                search_page && i.consume_key(Modifiers::NONE, Key::ArrowUp),
                search_page && i.consume_key(Modifiers::NONE, Key::PageDown),
                search_page && i.consume_key(Modifiers::NONE, Key::PageUp),
                search_page && i.consume_key(Modifiers::CTRL, Key::Enter),
                !settings_page && i.consume_key(Modifiers::NONE, Key::Enter),
                search_page && i.consume_key(Modifiers::CTRL | Modifiers::SHIFT, Key::C),
                i.consume_key(Modifiers::NONE, Key::Escape),
                i.consume_key(Modifiers::CTRL, Key::Comma),
                search_page && (i.consume_key(Modifiers::SHIFT, Key::F10) | i.consume_key(Modifiers::NONE, Key::Menu)),
                search_page && i.consume_key(Modifiers::NONE, Key::Tab),
            )
        });
        if settings {
            self.toggle_settings();
            return;
        }
        // Ctrl+1 … Ctrl+6: the tabs under the search box
        if search_page {
            const DIGITS: [Key; 6] = [Key::Num1, Key::Num2, Key::Num3, Key::Num4, Key::Num5, Key::Num6];
            let picked = ctx.input_mut(|i| DIGITS.iter().position(|&k| i.consume_key(Modifiers::CTRL, k)));
            if let Some(f) = picked.map(|n| Filter::ALL[n]).filter(|&f| f != self.filter) {
                self.filter = f;
                self.run_search();
                self.focus_search = true;
                return;
            }
        }
        if self.page == Page::Settings {
            if esc {
                self.page = Page::Search;
                self.focus_search = true;
            }
            return;
        }
        if self.page == Page::Welcome {
            if esc || enter {
                crate::welcome::finish(self);
            }
            return;
        }
        if tab {
            self.toggle_preview();
        }
        // Until the newest search answers, the rows on screen are an older
        // search's (and a letter typed this frame changes the search after
        // these keys): Enter waits for the new rows, the other file keys do
        // nothing.
        let typing = ctx.input(|i| {
            i.events.iter().any(|e| match e {
                egui::Event::Text(_) | egui::Event::Paste(_) | egui::Event::Cut => true,
                egui::Event::Key { key, pressed: true, .. } => *key == Key::Backspace,
                _ => false,
            })
        });
        // "The service is not running" hides the rows: no file key acts on them
        let offline = self.offline.is_some();
        let current = self.rows_generation == self.generation && !typing && !offline;
        if current {
            self.file_keys(ctx);
        }
        let last = self.rows.len().saturating_sub(1);
        let before = self.selected;
        // the grid: a line is `step` tiles; Left/Right move one tile, but
        // only where the search box has no use for them (cursor at its start
        // or end)
        let step = if self.grid_view() { self.grid_cols.max(1) } else { 1 };
        if step > 1 {
            let range = self.search_id.and_then(|id| egui::text_edit::TextEditState::load(ctx, id)).and_then(|s| s.cursor.char_range());
            let n = self.query.chars().count();
            let at = |pos: usize| range.is_none_or(|r| r.is_empty() && r.primary.index.0 == pos);
            let (left, right) = ctx.input_mut(|i| {
                (at(0) && i.consume_key(Modifiers::NONE, Key::ArrowLeft), at(n) && i.consume_key(Modifiers::NONE, Key::ArrowRight))
            });
            if right {
                self.selected = (self.selected + 1).min(last);
            }
            if left {
                self.selected = self.selected.saturating_sub(1);
            }
        }
        if step > 1 && (down || up) && !self.grid_segs.is_empty() {
            // the grid: each section starts its own line; keep the column
            let segs = &self.grid_segs;
            let k = segs.iter().position(|&(s, e)| (s..e).contains(&self.selected)).unwrap_or(0);
            let (s, e) = segs[k];
            let (line, col) = ((self.selected - s) / step, (self.selected - s) % step);
            if down {
                if s + (line + 1) * step + col < e {
                    self.selected += step;
                } else if s + (line + 1) * step < e {
                    self.selected = e - 1; // the last line is shorter
                } else if let Some(&(ns, ne)) = segs.get(k + 1) {
                    self.selected = (ns + col).min(ne - 1);
                }
            }
            if up {
                if line > 0 {
                    self.selected -= step;
                } else if k > 0 {
                    let (ps, pe) = segs[k - 1];
                    let last_line = (pe - ps - 1) / step;
                    self.selected = (ps + last_line * step + col).min(pe - 1);
                } else if self.query.trim().is_empty() || self.history_pos.is_some() {
                    self.recall_older(ctx);
                }
            }
            // the sections are last frame's: the results may have shrunk since
            self.selected = self.selected.min(last);
        } else {
            if down {
                self.selected = (self.selected + step).min(last);
            }
            if up {
                if self.selected < step && (self.query.trim().is_empty() || self.history_pos.is_some()) {
                    self.recall_older(ctx);
                } else if self.selected >= step {
                    self.selected -= step;
                }
            }
        }
        if pg_down {
            self.selected = (self.selected + page).min(last);
        }
        if pg_up {
            self.selected = self.selected.saturating_sub(page);
        }
        let moved = down || up || pg_down || pg_up || self.selected != before;
        if moved && current {
            if ctx.input(|i| i.modifiers.shift) {
                self.pick_range();
            } else {
                self.pick_one();
            }
        }
        if self.selected != before {
            self.scroll_to_selected = true;
        }
        if down || up || pg_down || pg_up || self.selected != before {
            self.list_moved = true;
            // moving in the list: the user picks the row, not Enter pressed before
            self.pending_open = None;
            // and Ctrl+C is for the file again, not for a label clicked before
            ctx.with_plugin(|s: &mut egui::text_selection::LabelSelectionState| s.clear_selection());
        }
        if menu && current && !self.is_launch(self.selected) {
            // at the row, not at the mouse, which can be on another monitor
            let ppp = ctx.pixels_per_point();
            let at = self.selected_rect.map(|r| ((r.left() + 44.0) * ppp, (r.bottom() - 4.0) * ppp)).map(|(x, y)| (x as i32, y as i32));
            self.explorer_menu(at);
        }
        if offline {
            // nothing to open on screen
        } else if (ctrl_enter || enter) && !current {
            // a letter typed this frame starts the next search after these keys
            self.pending_open = Some((ctrl_enter, self.generation + typing as u64));
        } else if ctrl_enter {
            self.open_selected(ctx, true);
        } else if enter {
            self.open_selected(ctx, false);
        }
        if copy && current && !self.is_launch(self.selected) {
            if let Some(row) = self.rows.get(self.selected) {
                let _ = row;
                let paths = self.chosen_paths();
                let text: Vec<_> = paths.iter().map(|p| crate::away::with_letter(p)).collect();
                ctx.copy_text(text.join("\r\n"));
                self.flash(if paths.len() > 1 { trn!("{n} path copied|{n} paths copied", paths.len()) } else { tr("Path copied").to_string() });
            }
        }
        if esc {
            self.pending_open = None;
            if !self.picked.is_empty() {
                self.pick_one();
            } else if self.query.is_empty() {
                self.hide(ctx);
            } else {
                self.query.clear();
                self.history_pos = None;
                self.run_search();
                // egui drops focus on Esc; keep typing in the search field
                self.focus_search = true;
            }
        }
    }

    /// F2 renames the selected file, Delete moves it to the Recycle Bin,
    /// Ctrl+C copies the file itself, as in Explorer. The search field keeps
    /// its own: Ctrl+C with text selected copies the text, Delete inside
    /// the text deletes a letter.
    fn file_keys(&mut self, ctx: &egui::Context) {
        let on_file = self.rows.get(self.selected).is_some() && !self.is_launch(self.selected);
        if !on_file {
            return;
        }
        let range = self.search_id.and_then(|id| egui::text_edit::TextEditState::load(ctx, id)).and_then(|s| s.cursor.char_range());
        let selected_text = range.is_some_and(|r| !r.is_empty());
        // text selected in a label (the path above the preview): Ctrl+C is for it
        let label_text = ctx.with_plugin(|s: &mut egui::text_selection::LabelSelectionState| s.has_selection()).unwrap_or(false);
        let at_end = range.is_none_or(|r| r.primary.index.0 >= self.query.chars().count());
        // Delete acts on the file only when the list is what the user is in:
        // they moved in the list since they last typed, or the box is empty
        // and was not typed in since the window came up (a box just emptied
        // with Delete is still the box). Never with Shift, Ctrl or Alt held.
        let list_focus = delete_is_for_list(self.query.is_empty(), self.list_moved, self.typed_since_shown);
        let (rename, delete, copy) = ctx.input_mut(|i| {
            let copy = !selected_text && !label_text && i.events.iter().any(|e| matches!(e, egui::Event::Copy));
            if copy {
                i.events.retain(|e| !matches!(e, egui::Event::Copy));
            }
            (
                i.consume_key(Modifiers::NONE, Key::F2),
                list_focus && !selected_text && at_end && i.modifiers.is_none() && pressed_once(i, Key::Delete),
                copy,
            )
        });
        if !(copy || rename || delete) {
            return;
        }
        let path = self.rows[self.selected].path.clone();
        let paths = self.chosen_paths();
        if let Some(away) = paths.iter().find(|p| crate::away::is_away_path(p)) {
            self.flash(crate::away::connect_first(away));
            return;
        }
        let network = paths.iter().any(|p| crate::win::is_network_path(p));
        self.remember_search();
        if copy {
            if network {
                let paths = paths.clone();
                self.background.run(move || Finished::Copied(crate::win::copy_files(&paths)));
            } else {
                let result = crate::win::copy_files(&paths);
                self.copied(result);
            }
        }
        if rename && paths.len() == 1 {
            let name = path.rsplit('\\').next().unwrap_or("").to_string();
            if !name.is_empty() && !name.ends_with(':') {
                let is_dir = self.rows[self.selected].is_dir;
                self.renaming = Some(Renaming { path, name, is_dir, fresh: true, error: None, busy: false });
            }
        } else if delete {
            if network {
                // no Recycle Bin there: ask first
                self.confirm_delete = Some(paths);
            } else {
                self.delete_files(paths, false);
            }
        }
    }

    /// Ctrl+C on a file: how it went.
    fn copied(&mut self, result: Result<(), String>) {
        match result {
            Ok(()) => self.flash(tr("Copied: paste it in a folder, an e-mail or a chat")),
            Err(e) => self.flash(e),
        }
    }

    /// Moves `paths` to the Recycle Bin (`permanent`: a drive without one,
    /// after the user said yes) and takes them off the list.
    fn delete_files(&mut self, paths: Vec<String>, permanent: bool) {
        self.focus_search = true;
        if paths.iter().any(|p| crate::win::is_network_path(p)) {
            // a NAS asleep can take a while to answer: off this thread
            self.background.run(move || Finished::Deleted { permanent, result: crate::win::recycle(None, &paths, permanent) });
            return;
        }
        let Some(hwnd) = self.hwnd else { return };
        let result = crate::win::recycle(Some(hwnd), &paths, permanent);
        self.deleted(permanent, result);
    }

    /// A deletion finished: the files gone go off the list.
    fn deleted(&mut self, permanent: bool, result: Result<Vec<String>, String>) {
        match result {
            Ok(gone) if gone.is_empty() => {}
            Ok(gone) => {
                for path in &gone {
                    self.take_off(path);
                }
                self.flash(match (gone.len(), permanent) {
                    (1, true) => tr("Deleted").to_string(),
                    (1, false) => tr("Moved to the Recycle Bin").to_string(),
                    (n, true) => trn!("{n} file deleted|{n} files deleted", n),
                    (n, false) => trn!("{n} file moved to the Recycle Bin|{n} files moved to the Recycle Bin", n),
                });
            }
            Err(e) => self.flash(e),
        }
    }

    /// The results chosen: those picked together, else the selected one.
    /// Never the apps on top, which are not files.
    fn chosen_paths(&self) -> Vec<String> {
        let one = std::iter::once(self.selected).filter(|_| self.picked.is_empty());
        let all = self.picked.iter().copied().chain(one);
        all.filter(|&i| !self.is_launch(i)).filter_map(|i| self.rows.get(i)).map(|r| r.path.clone()).collect()
    }

    /// Only the selected result from now on.
    fn pick_one(&mut self) {
        self.picked.clear();
        self.anchor = self.selected;
    }

    /// Everything between where Shift was first held and the selected result.
    fn pick_range(&mut self) {
        let last = self.rows.len().saturating_sub(1);
        let (from, to) = (self.anchor.min(self.selected), self.anchor.max(self.selected).min(last));
        let apps = self.launch_items.len();
        self.picked = (from.max(apps)..=to).collect();
        if self.picked.len() < 2 {
            self.picked.clear();
        }
    }

    /// Adds the selected result to those chosen, or takes it out.
    fn pick_toggle(&mut self, before: usize) {
        if self.is_launch(self.selected) || self.is_launch(before) {
            return self.pick_one();
        }
        if self.picked.is_empty() {
            self.picked.insert(before);
        }
        let i = self.selected;
        if !self.picked.remove(&i) || self.picked.is_empty() {
            self.picked.insert(i);
        } else if let Some(&near) = self.picked.range(..i).next_back().or_else(|| self.picked.iter().next()) {
            // the one taken out is not the selected one any more
            self.selected = near;
        }
        if self.picked.len() < 2 {
            self.picked.clear();
        }
        self.anchor = self.selected;
    }

    /// `n` rows came in at `at`: the same files stay chosen.
    fn shift_picked(&mut self, at: usize, n: usize) {
        let moved = |i: usize| if i >= at { i + n } else { i };
        self.anchor = moved(self.anchor);
        if !self.picked.is_empty() {
            self.picked = self.picked.iter().map(|&i| moved(i)).collect();
        }
    }

    /// What the file actions done off this thread came back with.
    fn take_finished(&mut self, ctx: &egui::Context) {
        while let Ok(done) = self.background.rx.try_recv() {
            match done {
                Finished::Opened { path, generation, result } => {
                    self.opening.remove(&path);
                    match result {
                        Ok(()) => {
                            crate::usage::record(&path);
                            // unless the user went on to something else meanwhile
                            if self.visible && generation == self.generation {
                                self.hide(ctx);
                            }
                        }
                        Err(e) => self.flash(e),
                    }
                }
                Finished::Copied(result) => self.copied(result),
                Finished::Deleted { permanent, result } => self.deleted(permanent, result),
                Finished::ServiceStarted(result) => {
                    self.starting_service = false;
                    match result {
                        // the next status, in a moment, takes the message away
                        Ok(()) => self.searcher.ask_status(),
                        Err(e) => self.flash(e),
                    }
                }
                Finished::Renamed { path, new_path, result } => self.renamed(&path, &new_path, result),
            }
        }
    }

    /// "Delete permanently?" for a file on a drive without a Recycle Bin.
    fn confirm_delete_box(&mut self, ctx: &egui::Context, p: &Palette) {
        let Some(paths) = self.confirm_delete.clone() else { return };
        let name = match paths.as_slice() {
            [one] => one.rsplit('\\').next().unwrap_or(one).to_string(),
            all => trn!("{n} file|{n} files", all.len()),
        };
        let (mut yes, mut no) = (false, false);
        let modal = egui::Modal::new(egui::Id::unique("confirm-delete"))
            .frame(
                Frame::NONE
                    .fill(p.surface)
                    .stroke(Stroke::new(1.0, p.border))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::same(18)),
            )
            .show(ctx, |ui| {
                ui.set_width(420.0);
                ui.label(egui::RichText::new(tr("Delete permanently?")).size(15.0).family(semibold()).color(p.text));
                ui.add_space(6.0);
                ui.add(egui::Label::new(egui::RichText::new(&name).size(13.0).color(p.text)).wrap());
                ui.add_space(4.0);
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(tr("This drive has no Recycle Bin: the file cannot be brought back.")).size(12.5).color(p.text2),
                    )
                    .wrap(),
                );
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    if crate::settings::button(ui, p, tr("Delete"), true).clicked() {
                        yes = true;
                    }
                    if crate::settings::button(ui, p, tr("Cancel"), false).clicked() {
                        no = true;
                    }
                });
                if ui.input(|i| i.key_pressed(Key::Escape)) {
                    no = true;
                }
            });
        if modal.should_close() {
            no = true;
        }
        if yes {
            self.confirm_delete = None;
            self.delete_files(paths, true);
        } else if no {
            self.confirm_delete = None;
            self.focus_search = true;
        }
    }

    /// The header of a set of identical files.
    fn dupe_label(&self, start: usize, len: usize) -> String {
        let size = self.rows.get(start).map_or(0, |r| r.size);
        trn!(
            "{n} IDENTICAL FILE · {size} EACH · {free} TO FREE|{n} IDENTICAL FILES · {size} EACH · {free} TO FREE",
            len as u64,
            size = shell::size(size),
            free = shell::size(size * (len as u64).saturating_sub(1))
        )
    }

    /// Takes row `i` off the list (a file just deleted), keeping the
    /// sections and the count right.
    fn remove_row(&mut self, i: usize) {
        if i >= self.rows.len() {
            return;
        }
        // in a `dupe:` list a set left with one file goes whole; rows outside
        // the sets (found by "search them too") go alone
        let (start, len) = match dupe_removal(&mut self.dupe_sets, i) {
            Some(cut) => {
                self.total = self.dupe_sets.len() as u64;
                cut
            }
            None => {
                let named_end = self.close_start.or(self.network_start).or(self.content_start).unwrap_or(self.rows.len());
                // a `dupe:` list counts its sets, not its rows
                if self.dupe_sets.is_empty() && i >= self.launch_items.len() && i < named_end {
                    self.total = self.total.saturating_sub(1);
                }
                for s in self.dupe_sets.iter_mut().filter(|s| s.0 > i) {
                    s.0 -= 1;
                }
                (i, 1)
            }
        };
        for gone in self.rows.drain(start..start + len) {
            self.thumbs.forget(&gone.path);
        }
        for s in [&mut self.close_start, &mut self.network_start, &mut self.content_start, &mut self.meaning_start].into_iter().flatten() {
            if *s > start {
                *s = s.saturating_sub(len).max(start);
            }
        }
        if self.meaning_start == Some(self.rows.len()) {
            self.meaning_start = None;
        }
        // a section left empty goes away with its header
        if self.content_start == Some(self.rows.len()) {
            self.content_start = None;
        }
        if self.network_start.is_some() && self.network_start == Some(self.content_start.unwrap_or(self.rows.len())) {
            self.network_start = None;
        }
        if self.close_start.is_some() && self.close_start == Some(self.network_start.or(self.content_start).unwrap_or(self.rows.len())) {
            self.close_start = None;
        }
        self.selected = self.selected.min(self.rows.len().saturating_sub(1));
        self.pick_one();
    }

    /// The rename box (F2): the name, with the part before the extension
    /// selected, as in Explorer. Enter renames, Esc or a click outside cancels.
    fn rename_box(&mut self, ctx: &egui::Context, p: &Palette) {
        let Some(r) = self.renaming.as_mut() else {
            if std::mem::take(&mut self.refocus_after_rename) {
                self.focus_search = true;
            }
            return;
        };
        let id = egui::Id::unique("rename-field");
        let (mut apply, mut cancel) = (false, false);
        let modal = egui::Modal::new(egui::Id::unique("rename"))
            .frame(
                Frame::NONE
                    .fill(p.surface)
                    .stroke(Stroke::new(1.0, p.border))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::same(18)),
            )
            .show(ctx, |ui| {
                ui.set_width(420.0);
                ui.label(egui::RichText::new(tr("Rename")).size(15.0).family(semibold()).color(p.text));
                ui.add_space(10.0);
                let field = egui::TextEdit::singleline(&mut r.name)
                    .id(id)
                    .desired_width(f32::INFINITY)
                    .font(FontId::proportional(14.0))
                    .margin(Margin::symmetric(8, 6));
                let resp = ui.add(field);
                // Just opened: focus the field with the name before the
                // extension selected. The modal's first frame only measures
                // it (focus is dropped there), so ask until it holds.
                if r.fresh {
                    if resp.has_focus() {
                        r.fresh = false;
                    } else {
                        resp.request_focus();
                        let stem = match r.name.rfind('.') {
                            Some(dot) if dot > 0 && !r.is_dir => r.name[..dot].chars().count(),
                            _ => r.name.chars().count(),
                        };
                        let mut state = egui::text_edit::TextEditState::load(ui.ctx(), id).unwrap_or_default();
                        state.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                            egui::text::CCursor::new(0),
                            egui::text::CCursor::new(stem),
                        )));
                        state.store(ui.ctx(), id);
                        ui.ctx().request_repaint();
                    }
                }
                if resp.changed() {
                    r.error = None;
                }
                if resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                    apply = true;
                }
                if let Some(e) = &r.error {
                    ui.add_space(6.0);
                    ui.label(egui::RichText::new(e).size(12.5).color(p.warn));
                }
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    if crate::settings::button(ui, p, tr("Rename"), true).clicked() {
                        apply = true;
                    }
                    if crate::settings::button(ui, p, tr("Cancel"), false).clicked() {
                        cancel = true;
                    }
                });
            });
        if modal.should_close() {
            cancel = true;
        }
        if apply {
            self.apply_rename();
        } else if cancel {
            self.renaming = None;
        }
        if self.renaming.is_none() {
            self.refocus_after_rename = true;
            ctx.request_repaint();
        }
    }

    fn apply_rename(&mut self) {
        let Some(r) = self.renaming.as_mut() else { return };
        let name = windows_name(&r.name).to_string();
        let old = r.path.rsplit('\\').next().unwrap_or("");
        if name.is_empty() || name == old {
            self.renaming = None;
            return;
        }
        if name.contains(['\\', '/', ':', '*', '?', '"', '<', '>', '|']) {
            r.error = Some(tr("A name cannot contain \\ / : * ? \" < > or a vertical bar").to_string());
            return;
        }
        let parent = r.path.rsplit_once('\\').map_or("", |(p, _)| p);
        let new_path = format!("{parent}\\{name}");
        // same name in other letters (raport -> Raport, ș -> Ș) is a rename, not a clash
        let check = name.to_lowercase() != old.to_lowercase();
        let path = r.path.clone();
        if crate::win::is_network_path(&path) {
            // a NAS asleep can take a while to answer: the check and the
            // rename are done off this thread; the box waits for them
            if r.busy {
                return;
            }
            r.busy = true;
            self.background.run(move || {
                let result = if check && std::path::Path::new(&new_path).exists() {
                    Err(tr("There is already a file or folder with this name here.").to_string())
                } else {
                    crate::win::rename(None, &path, &name)
                };
                Finished::Renamed { path, new_path, result }
            });
            return;
        }
        if check && std::path::Path::new(&new_path).exists() {
            r.error = Some(tr("There is already a file or folder with this name here.").to_string());
            return;
        }
        let Some(hwnd) = self.hwnd else { return };
        let result = crate::win::rename(Some(hwnd), &path, &name);
        self.renamed(&path, &new_path, result);
    }

    /// A rename finished: the rows follow it, and the box closes (or says
    /// what went wrong, if it is still open for that file).
    fn renamed(&mut self, path: &str, new_path: &str, result: Result<bool, String>) {
        let box_open = self.renaming.as_ref().is_some_and(|r| r.path == path);
        match result {
            Ok(done) => {
                if box_open {
                    self.renaming = None;
                }
                if done {
                    // the row, and (a folder) the rows of what is inside it
                    let inside = format!("{path}\\");
                    for row in self.rows.iter_mut() {
                        if row.path == path {
                            row.path = new_path.to_string();
                        } else if row.path.starts_with(&inside) {
                            row.path = format!("{new_path}{}", &row.path[path.len()..]);
                        }
                    }
                    self.flash(tr("Renamed"));
                }
            }
            Err(e) => match self.renaming.as_mut().filter(|_| box_open) {
                Some(r) => {
                    r.error = Some(e);
                    r.busy = false;
                }
                None => self.flash(e),
            },
        }
    }

    fn toggle_preview(&mut self) {
        self.preview.open = !self.preview.open;
        self.settings.preview = self.preview.open;
        self.settings.save();
        self.focus_search = true;
    }

    fn toggle_settings(&mut self) {
        if self.page == Page::Settings {
            self.page = Page::Search;
            self.focus_search = true;
        } else {
            self.page = Page::Settings;
            self.searcher.ask_config();
        }
    }

    /// The search field: one quiet surface with a hairline; on focus a soft
    /// accent ring. Clear button or the shortcut on the right, then the
    /// preview and settings buttons.
    fn search_card(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let focused = self.search_id.is_some_and(|id| ui.ctx().memory(|m| m.has_focus(id)));
        let frame = Frame::NONE
            .fill(p.surface)
            .stroke(Stroke::new(1.0, if focused { theme::with_alpha(p.accent, 0.9) } else { p.border }))
            .corner_radius(CornerRadius::same(12))
            .inner_margin(Margin { left: 16, right: 8, top: 8, bottom: 8 });
        let out = frame.show(ui, |ui| {
            ui.horizontal(|ui| {
                let (icon_rect, _) = ui.allocate_exact_size(Vec2::new(20.0, 32.0), Sense::hover());
                icons::paint(ui.painter(), icon_rect, Icon::Search, if focused { p.accent } else { p.text3 });
                ui.add_space(8.0);
                let right_w = 190.0;
                let edit = egui::TextEdit::singleline(&mut self.query)
                    .hint_text(egui::RichText::new(tr("Search files, folders, documents…")).size(18.0).color(p.text3))
                    .font(FontId::proportional(18.0))
                    .text_color(p.text)
                    .frame(Frame::NONE)
                    .margin(Vec2::new(0.0, 5.0))
                    // Tab toggles the preview on the results page instead of moving focus
                    .lock_focus(self.page == Page::Search)
                    .desired_width((ui.available_width() - right_w).max(120.0));
                let resp = ui.add(edit);
                self.search_id = Some(resp.id);
                if self.focus_search {
                    resp.request_focus();
                    self.focus_search = false;
                }
                if resp.changed() {
                    self.history_pos = None;
                    self.list_moved = false;
                    self.typed_since_shown = true;
                    if self.page == Page::Welcome {
                        crate::welcome::finish(self);
                    }
                    self.page = Page::Search;
                    self.run_search();
                }
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 2.0;
                    let gear =
                        icon_button(ui, p, IconKind::Gear, self.page == Page::Settings).on_hover_text(tr("Settings (Ctrl+,)"));
                    if gear.clicked() {
                        self.toggle_settings();
                    }
                    if self.page == Page::Search {
                        let tip = if self.preview.open {
                            tr("Hide the preview (Tab)")
                        } else {
                            tr("Show the preview (Tab)")
                        };
                        if icon_button(ui, p, IconKind::Preview, self.preview.open).on_hover_text(tip).clicked() {
                            self.toggle_preview();
                        }
                    }
                    // a hairline between the buttons and the field's own controls
                    let (sep, _) = ui.allocate_exact_size(Vec2::new(13.0, 20.0), Sense::hover());
                    ui.painter().vline(sep.center().x, sep.y_range(), Stroke::new(1.0, p.border));
                    if !self.query.is_empty() {
                        if icon_button(ui, p, IconKind::Close, false).on_hover_text(tr("Clear (Esc)")).clicked() {
                            self.query.clear();
                            self.history_pos = None;
                            self.run_search();
                            self.focus_search = true;
                        }
                    } else if let Some(k) = self.hotkey_label() {
                        key_hint(ui, p, &k);
                    }
                    let help = icon_button(ui, p, IconKind::Help, self.help_open).on_hover_text(tr("Search commands (F1)"));
                    if help.clicked() {
                        self.help_open = !self.help_open;
                        // the commands are for searching: show them over the results
                        self.page = Page::Search;
                    }
                });
            });
        });
        self.search_rect = out.response.rect;
        if focused {
            // soft focus ring outside the hairline
            let r = out.response.rect.expand(2.5);
            ui.painter().rect_stroke(r, 14.0, Stroke::new(3.0, theme::with_alpha(p.accent, 0.16)), egui::StrokeKind::Middle);
        }
    }

    /// Filters as quiet tabs: the chosen one in full colour with a thin
    /// accent underline, a hairline under the whole row.
    fn filter_chips(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let row = ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 22.0;
            ui.add_space(4.0);
            for f in Filter::ALL {
                if tab(ui, p, f.label(), self.filter == f).clicked() && self.filter != f {
                    self.filter = f;
                    self.run_search();
                    self.focus_search = true;
                }
            }
        });
        let r = row.response.rect;
        ui.painter().hline(ui.max_rect().x_range(), r.bottom(), Stroke::new(1.0, p.line));
    }

    fn results(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, p: &Palette) {
        if let Some(msg) = self.offline.clone() {
            empty_state(
                ui,
                p,
                Icon::Plug,
                p.error,
                tr("The whereti service is not running"),
                &trf!("It keeps the index and answers the searches. Windows asks for permission to start it. ({msg})", msg),
                &[],
            );
            ui.add_space(16.0);
            ui.vertical_centered(|ui| {
                if self.starting_service {
                    ui.add(egui::Spinner::new().size(18.0).color(p.text3));
                } else if crate::settings::button(ui, p, tr("Start it"), true).clicked() {
                    self.starting_service = self.background.run(|| Finished::ServiceStarted(shell::start_service()));
                }
            });
            return;
        }
        self.update_banner(ui, p);
        self.drive_banner(ui, p);
        self.scan_strip(ui, p);
        if self.rows.is_empty() && self.content_pending {
            ui.add_space(30.0);
            ui.vertical_centered(|ui| {
                ui.add(egui::Spinner::new().size(18.0).color(p.text3));
                ui.add_space(6.0);
                ui.label(egui::RichText::new(tr("Looking inside files too…")).size(13.0).color(p.text3));
            });
            return;
        }
        // Searching before the index is built: say so instead of "nothing found".
        let building = self.status.as_ref().filter(|s| s.state != "ready");
        if self.rows.is_empty() && building.is_some() {
            let s = building.cloned().unwrap_or_default();
            empty_state(
                ui,
                p,
                Icon::Clock,
                p.accent,
                tr("The index is still being built"),
                &trf!("{state}. Results appear as soon as it is ready, usually within a minute.", state = state_ro(&s.state)),
                &[],
            );
            return;
        }
        if self.rows.is_empty() {
            let recent = self.query.trim().is_empty() && self.filter == Filter::All;
            // say what was searched, and where text is not read: "nothing
            // found" alone reads as "it is not on this PC"
            let words = !highlight_needles(&self.query).is_empty();
            if !recent && words && self.settings.config.is_none() && !self.config_asked {
                self.config_asked = true;
                self.searcher.ask_config();
            }
            let problems = if recent { Vec::new() } else { self.query_problems(ctx) };
            let query = self.query.trim();
            let (title, sub) = if recent {
                (tr("Nothing opened recently"), tr("Files you open and download show up here.").to_string())
            } else if !problems.is_empty() {
                (tr("Nothing found"), problems.join("\n"))
            } else if !words {
                (tr("Nothing found"), trf!("No file matches “{query}”. Try:", query))
            } else if let Some(s) = &self.status {
                let names = whereti_i18n::number(s.entries);
                let docs = whereti_i18n::number(s.content.files);
                (
                    tr("Nothing found"),
                    trf!("Searched the file names ({names}) and the text of the documents read ({docs}): none has “{query}”. Try:", names, docs, query),
                )
            } else {
                (tr("Nothing found"), trf!("No file has “{query}” in its name or text. Try:", query))
            };
            let icon = if recent { Icon::Clock } else { Icon::Search };
            if let Some(example) = empty_state(ui, p, icon, p.text3, title, &sub, &[tr("invoice"), "ext:pdf", "dm:today", "*.jpg"]) {
                self.query = example.to_string();
                self.history_pos = None;
                self.filter = Filter::All;
                self.run_search();
                self.focus_search = true;
                return;
            }
            if !recent && words && problems.is_empty() {
                if let Some(places) = self.content_places() {
                    ui.add_space(18.0);
                    let mut open = false;
                    ui.vertical_centered(|ui| {
                        let text = trf!(
                            "The text of PDF and Office documents is read on every drive; that of text files, code and screenshots only in {places} (screenshots also in Pictures).",
                            places
                        );
                        ui.set_max_width(520.0);
                        ui.label(egui::RichText::new(text).size(12.0).color(p.text3));
                        ui.add_space(4.0);
                        open = ui.link(egui::RichText::new(tr("Choose folders")).size(12.0).color(p.accent)).clicked();
                    });
                    if open {
                        self.settings.section = crate::settings::Section::Search;
                        self.page = Page::Settings;
                        self.searcher.ask_config();
                    }
                }
            }
            return;
        }
        ui.add_space(10.0);
        if let Some(d) = &self.file_dialog {
            let title = if d.title.trim().is_empty() { tr("Open / Save").to_string() } else { d.title.clone() };
            let text = trf!("Enter takes “{window}” to the folder of the result.", window = title);
            Frame::NONE
                .fill(p.accent_soft)
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(egui::RichText::new(text).size(13.0).color(p.accent));
                });
            ui.add_space(8.0);
        }
        if self.recent_mode && self.past_searches(ui, p) {
            return;
        }
        let launch_n = self.launch_items.len();
        let header = if self.recent_mode {
            tr("RECENT").to_string()
        } else if launch_n > 0 {
            tr("APPS AND SETTINGS").to_string()
        } else if let Some(&(start, len)) = self.dupe_sets.first() {
            self.dupe_label(start, len)
        } else if self.close_start == Some(0) {
            tr("CLOSE MATCHES").to_string()
        } else if self.content_start == Some(0) {
            tr("NO NAME MATCHES").to_string()
        } else {
            trn!("{n} RESULT|{n} RESULTS", self.total)
        };
        // the order, for a typed search (recent files and filters alone are
        // newest first; identical files come by the space they free)
        let can_order = !self.recent_mode && self.dupe_sets.is_empty() && !self.query.trim().is_empty();
        let mut picked = None;
        ui.horizontal(|ui| {
            ui.add_space(12.0);
            ui.label(egui::RichText::new(header).size(11.0).color(p.text3).family(semibold()));
            if can_order {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.add_space(8.0);
                    egui::ComboBox::from_id_salt("order")
                        .selected_text(egui::RichText::new(order_label(self.order)).size(11.5).color(p.text2))
                        .show_ui(ui, |ui| {
                            for o in [Sort::Relevance, Sort::Modified, Sort::Size, Sort::Name] {
                                if ui.selectable_label(self.order == o, order_label(o)).clicked() {
                                    picked = Some(o);
                                }
                            }
                        })
                        .response
                        .on_hover_text(tr("Order of the results"));
                });
            }
        });
        if let Some(o) = picked.filter(|&o| o != self.order) {
            self.order = o;
            self.run_search();
        }
        ui.add_space(6.0);
        for w in self.warnings.clone().into_iter().chain(self.query_problems(ctx)) {
            ui.horizontal(|ui| {
                ui.add_space(8.0);
                ui.label(egui::RichText::new(w).size(12.0).color(p.warn));
            });
        }

        if self.grid_view() {
            self.results_grid(ui, ctx, p);
            return;
        }

        // The list: name results, the section header, content results (taller,
        // with a snippet). Heights differ, so the list is virtualised here:
        // only the items in view are laid out and painted.
        // Items: apps and settings, then the files' header, the files, then
        // "found in contents" and those files.
        let content_start = self.content_start;
        let close_start = self.close_start;
        let section = self.content_section_label();
        let mut labels: Vec<String> = Vec::new();
        let mut list: Vec<Item> = Vec::with_capacity(self.rows.len() + 2);
        let mut item_of_row = Vec::with_capacity(self.rows.len());
        for i in 0..self.rows.len() {
            if launch_n > 0 && i == launch_n && content_start != Some(i) && close_start != Some(i) {
                let files = if self.total == 0 { tr("FILES").to_string() } else { trn!("{n} RESULT|{n} RESULTS", self.total) };
                labels.push(files);
                list.push(Item::Section(labels.len() - 1));
            }
            if let Some(&(start, len)) = self.dupe_sets.iter().skip(1).find(|(s, _)| *s == i) {
                labels.push(self.dupe_label(start, len));
                list.push(Item::Section(labels.len() - 1));
            }
            if self.network_start == Some(i) {
                labels.push(self.network_section_label(i));
                list.push(Item::Section(labels.len() - 1));
            }
            if close_start == Some(i) && i > 0 {
                labels.push(tr("CLOSE MATCHES").to_string());
                list.push(Item::Section(labels.len() - 1));
            }
            if self.meaning_start == Some(i) {
                labels.push(tr("CLOSE IN MEANING").to_string());
                list.push(Item::Section(labels.len() - 1));
            }
            if content_start == Some(i) && self.meaning_start != Some(i) {
                labels.push(section.clone());
                list.push(Item::Section(labels.len() - 1));
            }
            item_of_row.push(list.len());
            list.push(Item::Row(i));
        }
        let items = list.len();
        let height_of = |item: usize| match list[item] {
            Item::Section(_) => ROW_HEIGHT,
            Item::Row(i) if content_start.is_some_and(|s| i >= s) => CONTENT_ROW_HEIGHT,
            Item::Row(_) => ROW_HEIGHT,
        };
        let mut tops = Vec::with_capacity(items + 1);
        let mut y = 0.0;
        for item in 0..items {
            tops.push(y);
            y += height_of(item);
        }
        tops.push(y);
        let total = y;
        let item_of = |row: usize| item_of_row.get(row).copied().unwrap_or(0);

        let mut area = egui::ScrollArea::vertical().auto_shrink([false, false]);
        // Keep the selected row visible after keyboard moves.
        // (the first frame does not know the view height yet: wait for it)
        if self.scroll_to_selected && self.view_height > 0.0 && !self.rows.is_empty() {
            let it = item_of(self.selected.min(self.rows.len() - 1));
            let (top, bottom) = (tops[it], tops[it + 1]);
            let mut off = self.scroll_offset;
            if top < off {
                off = top;
            } else if bottom > off + self.view_height {
                off = bottom - self.view_height;
            }
            area = area.vertical_scroll_offset(off.max(0.0));
            self.scroll_to_selected = false;
        }
        let mut clicked: Option<(usize, bool)> = None;
        let mut dragged: Option<usize> = None;
        let mut menu_for: Option<usize> = None;
        let needles = highlight_needles(&self.query);
        self.snippets.begin_frame(&needles);
        let mut selected_rect = None;
        let rows = &self.rows;
        let launch_items = &self.launch_items;
        let file_icons = &mut self.file_icons;
        let snippets = &mut self.snippets;
        let copies = &self.copies;
        let selected = self.selected;
        let picked = &self.picked;
        let tz = self.tz;
        let now = now_minutes();
        let list_id = ui.scope_id().with("results");
        let out = area.show_viewport(ui, |ui, viewport| {
            let (whole, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), total), Sense::hover());
            let first = tops.partition_point(|&t| t + 80.0 < viewport.min.y).saturating_sub(1);
            for (item, &top) in tops.iter().enumerate().take(items).skip(first) {
                if top > viewport.max.y {
                    break;
                }
                let rect = Rect::from_min_size(
                    Pos2::new(whole.left(), whole.top() + top),
                    Vec2::new(whole.width(), height_of(item)),
                );
                let i = match list[item] {
                    Item::Section(k) => {
                        paint_section(ui, p, rect, &labels[k]);
                        continue;
                    }
                    Item::Row(i) => i,
                };
                if i == selected {
                    selected_rect = Some(rect);
                }
                let row = &rows[i];
                if let Some(it) = launch_items.get(i) {
                    let resp = ui.interact(rect, list_id.with(i), Sense::click());
                    let kind = match it.kind {
                        crate::launch::Kind::App => tr("App"),
                        crate::launch::Kind::Setting => tr("Windows settings"),
                        crate::launch::Kind::ControlPanel => tr("Control Panel"),
                    };
                    resp.widget_info(|| {
                        egui::WidgetInfo::selected(egui::Role::ListBoxOption, true, i == selected, format!("{}, {kind}", it.name))
                    });
                    let icon = file_icons.get_shell(ui.ctx(), &it.target);
                    paint_launch_row(ui, p, rect, it, icon.as_ref(), i == selected, resp.hovered(), &needles);
                    if resp.double_clicked() {
                        clicked = Some((i, true));
                    } else if resp.clicked() {
                        clicked = Some((i, false));
                    }
                    continue;
                }
                let chosen = i == selected || picked.contains(&i);
                let resp = ui.interact(rect, list_id.with(i), Sense::click_and_drag());
                // name, then folder: what a screen reader says for the row
                resp.widget_info(|| {
                    let (folder, name) = row.path.rsplit_once('\\').unwrap_or(("", row.path.as_str()));
                    let folder = crate::away::shown_folder(folder);
                    egui::WidgetInfo::selected(egui::Role::ListBoxOption, true, chosen, format!("{name}, {folder}"))
                });
                let icon = file_icons.get(ui.ctx(), &row.path, row.is_dir);
                if content_start.is_some_and(|s| i >= s) {
                    let line = snippets.get(row);
                    let others = copies.get(&row.path).map_or(&[][..], |v| v.as_slice());
                    let hovered = resp.hovered();
                    paint_content_row(ui, p, rect, row, icon.as_ref(), &line, others, chosen, hovered, tz, now, &needles);
                    if hovered && !others.is_empty() {
                        // where the other copies are
                        let folders: Vec<_> =
                            others.iter().map(|o| crate::away::shown_folder(o.rsplit_once('\\').map_or(o.as_str(), |x| x.0))).collect();
                        let text = format!("{}\n{}", tr("The same file is also in:"), folders.join("\n"));
                        egui::Tooltip::for_widget(&resp).show(|ui| {
                            ui.label(text);
                        });
                    }
                } else {
                    paint_row(ui, p, rect, row, icon.as_ref(), chosen, resp.hovered(), tz, now, &needles);
                }
                if resp.drag_started() {
                    dragged = Some(i);
                } else if resp.secondary_clicked() {
                    menu_for = Some(i);
                } else if resp.double_clicked() {
                    clicked = Some((i, true));
                } else if resp.clicked() {
                    clicked = Some((i, false));
                }
            }
        });
        self.snippets.end_frame();
        self.selected_rect = selected_rect;
        self.scroll_offset = out.state.clamped_offset().y;
        self.view_height = out.inner_rect.height();
        self.after_list(ctx, clicked, dragged, menu_for);
    }

    /// A click, double click, drag or right click on result `i`.
    fn after_list(&mut self, ctx: &egui::Context, clicked: Option<(usize, bool)>, dragged: Option<usize>, menu_for: Option<usize>) {
        if clicked.is_some() || menu_for.is_some() || dragged.is_some() {
            self.list_moved = true;
            self.pending_open = None;
        }
        // a right click or a drag on one of those chosen is for all of them
        if let Some(i) = menu_for.or(dragged) {
            self.selected = i;
            if !self.picked.contains(&i) {
                self.pick_one();
            }
        }
        if let Some((i, open)) = clicked {
            let before = std::mem::replace(&mut self.selected, i);
            let keys = ctx.input(|i| i.modifiers);
            if keys.ctrl {
                self.pick_toggle(before);
                self.focus_search = true;
                return;
            }
            if keys.shift {
                self.pick_range();
                self.focus_search = true;
                return;
            }
            self.pick_one();
            if open {
                self.open_selected(ctx, false);
            }
            self.focus_search = true;
        }
        // Drag a result out to Explorer, the desktop, a mail…
        if let (Some(_), Some(hwnd)) = (dragged, self.hwnd) {
            let paths = self.chosen_paths();
            if let Some(away) = paths.iter().find(|p| crate::away::is_away_path(p)) {
                self.flash(crate::away::connect_first(away));
                ctx.stop_dragging();
                return;
            }
            self.remember_search();
            shell::trace(format!("drag start: {} files", paths.len()));
            let result = crate::win::drag_files(hwnd, &paths);
            shell::trace(format!("drag end: {result:?}"));
            if let Err(e) = result {
                self.flash(e);
            }
            // The OS ran its own drag loop and swallowed the mouse release.
            ctx.stop_dragging();
        }
        // Right click: the Explorer menu for that file.
        if menu_for.is_some() {
            self.explorer_menu(None);
        }
    }

    /// The Explorer menu for the results chosen, at `at` (pixels in the
    /// window), or at the mouse.
    fn explorer_menu(&mut self, at: Option<(i32, i32)>) {
        let (Some(hwnd), paths) = (self.hwnd, self.chosen_paths()) else { return };
        if paths.is_empty() {
            return;
        }
        if let Some(away) = paths.iter().find(|p| crate::away::is_away_path(p)) {
            self.flash(crate::away::connect_first(away));
            return;
        }
        match crate::win::context_menu(hwnd, &paths, at) {
            // it may have deleted or moved the files (a NAS is not asked: it
            // can take long to answer)
            Ok(true) if !paths.iter().any(|p| crate::win::is_network_path(p)) => {
                self.menu_check = Some((paths, Instant::now() + Duration::from_millis(300), 5));
            }
            Ok(_) => {}
            Err(e) => self.flash(e),
        }
    }

    /// After a command from the Explorer menu: a file that is gone leaves
    /// the list. Explorer can take a moment (it asks first), so a few looks.
    fn check_after_menu(&mut self, ctx: &egui::Context) {
        let Some((mut paths, at, tries)) = self.menu_check.take() else { return };
        let now = Instant::now();
        if now < at {
            ctx.request_repaint_after(at - now);
            self.menu_check = Some((paths, at, tries));
            return;
        }
        let gone = |p: &String| std::fs::symlink_metadata(p).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound);
        let off: Vec<String> = paths.extract_if(.., |p| gone(p)).collect();
        for path in &off {
            self.take_off(path);
        }
        if tries > 1 && !paths.is_empty() {
            ctx.request_repaint_after(Duration::from_secs(1));
            self.menu_check = Some((paths, now + Duration::from_secs(1), tries - 1));
        }
    }

    /// Takes a file off the list, and (a folder) what was inside it. The
    /// apps on top are not files: left as they are.
    fn take_off(&mut self, path: &str) {
        let (inside, apps) = (format!("{path}\\"), self.launch_items.len());
        let gone = |r: &Row| r.path == path || r.path.starts_with(&inside);
        while let Some(i) = self.rows.iter().skip(apps).position(gone).map(|i| i + apps) {
            self.remove_row(i);
        }
    }

    /// Pictures as a grid of thumbnails: the Images filter.
    fn grid_view(&self) -> bool {
        self.page == Page::Search && self.filter == Filter::Images && self.launch_items.is_empty()
    }

    /// The Images grid: square-ish tiles with Windows' thumbnail and the
    /// name, virtualised by line like the list.
    fn results_grid(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, p: &Palette) {
        const MIN_TILE: f32 = 156.0;
        const GAP: f32 = 10.0;
        const NAME_H: f32 = 30.0;
        self.thumbs.receive(ctx);
        let width = (ui.available_width() - 4.0).max(MIN_TILE);
        let cols = (((width + GAP) / (MIN_TILE + GAP)).floor() as usize).max(1);
        let tile_w = (width - GAP * (cols - 1) as f32) / cols as f32;
        let image_h = (tile_w * 0.75).round();
        let line_h = image_h + NAME_H + GAP;
        self.grid_cols = cols;
        self.grid_page = ((self.view_height / line_h).floor().max(1.0) as usize) * cols;
        // the sections, as in the list: each starts a new line under its header
        const HEADER_H: f32 = 34.0;
        let n = self.rows.len();
        let mut starts: Vec<(usize, Option<String>)> = vec![(0, None)];
        let mut add = |at: Option<usize>, label: String| {
            if let Some(at) = at.filter(|&a| a < n) {
                starts.retain(|(s, _)| *s != at || at == 0);
                if at == 0 {
                    starts[0].1 = None; // the list's own header says it
                } else {
                    starts.push((at, Some(label)));
                }
            }
        };
        add(self.close_start, tr("CLOSE MATCHES").to_string());
        if let Some(s) = self.network_start {
            add(Some(s), self.network_section_label(s));
        }
        if self.content_start != self.meaning_start {
            add(self.content_start, self.content_section_label());
        }
        add(self.meaning_start, tr("CLOSE IN MEANING").to_string());
        starts.sort_by_key(|(s, _)| *s);
        // (top, first row, end row, header)
        let mut segs: Vec<(f32, usize, usize, Option<String>)> = Vec::new();
        let mut y = 0.0;
        for (k, (start, label)) in starts.iter().enumerate() {
            let end = starts.get(k + 1).map_or(n, |s| s.0);
            if end <= *start {
                continue;
            }
            segs.push((y, *start, end, label.clone()));
            y += if label.is_some() { HEADER_H } else { 0.0 } + (end - start).div_ceil(cols) as f32 * line_h;
        }
        let total = y;
        self.grid_segs = segs.iter().map(|(_, s, e, _)| (*s, *e)).collect();
        let top_of = |i: usize| -> f32 {
            segs.iter().find(|(_, s, e, _)| (*s..*e).contains(&i)).map_or(0.0, |(top, s, _, l)| {
                let line = (i - s) / cols;
                // the first line shows its section's header too
                if line == 0 {
                    *top
                } else {
                    top + if l.is_some() { HEADER_H } else { 0.0 } + line as f32 * line_h
                }
            })
        };

        let mut area = egui::ScrollArea::vertical().auto_shrink([false, false]);
        if self.scroll_to_selected && self.view_height > 0.0 && !self.rows.is_empty() {
            let top = top_of(self.selected.min(self.rows.len() - 1));
            let mut off = self.scroll_offset;
            if top < off {
                off = top;
            } else if top + line_h > off + self.view_height {
                off = top + line_h - self.view_height;
            }
            area = area.vertical_scroll_offset(off.max(0.0));
            self.scroll_to_selected = false;
        }
        let (mut clicked, mut dragged, mut menu_for) = (None, None, None);
        let mut selected_rect = None;
        let rows = &self.rows;
        let thumbs = &mut self.thumbs;
        let file_icons = &mut self.file_icons;
        let selected = self.selected;
        let picked = &self.picked;
        let grid_id = ui.scope_id().with("grid");
        let out = area.show_viewport(ui, |ui, viewport| {
            let (whole, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), total), Sense::hover());
            for (seg_top, start, end, label) in &segs {
                let header = if label.is_some() { HEADER_H } else { 0.0 };
                if let Some(label) = label {
                    let r = Rect::from_min_size(Pos2::new(whole.left(), whole.top() + seg_top), Vec2::new(whole.width(), HEADER_H));
                    if r.intersects(viewport.translate(whole.min.to_vec2())) {
                        paint_section(ui, p, r, label);
                    }
                }
                let body = seg_top + header;
                let seg_lines = (end - start).div_ceil(cols);
                let first = ((viewport.min.y - body) / line_h).floor().max(0.0) as usize;
                let last = (((viewport.max.y - body) / line_h).ceil().max(0.0) as usize).min(seg_lines);
                for line in first..last {
                for col in 0..cols {
                    let i = start + line * cols + col;
                    if i >= *end {
                        break;
                    }
                    let Some(row) = rows.get(i) else { break };
                    let tile = Rect::from_min_size(
                        Pos2::new(whole.left() + col as f32 * (tile_w + GAP), whole.top() + body + line as f32 * line_h),
                        Vec2::new(tile_w, image_h + NAME_H),
                    );
                    let resp = ui.interact(tile, grid_id.with(i), Sense::click_and_drag());
                    let name = row.path.rsplit('\\').next().unwrap_or(&row.path);
                    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::ListBoxOption, true, i == selected, name));
                    let painter = ui.painter_at(tile.expand(2.0));
                    let is_sel = i == selected || picked.contains(&i);
                    if i == selected {
                        selected_rect = Some(tile);
                    }
                    let fill = if is_sel { p.accent_soft } else if resp.hovered() { p.hover } else { p.surface };
                    painter.rect_filled(tile, 10.0, fill);
                    if is_sel {
                        painter.rect_stroke(tile, 10.0, Stroke::new(2.0, p.accent), egui::StrokeKind::Inside);
                    }
                    let image_rect = Rect::from_min_size(tile.min, Vec2::new(tile_w, image_h)).shrink(6.0);
                    match thumbs.get(&row.path) {
                        Some(tex) => {
                            // fill the tile, cropping the middle (as Explorer's tiles)
                            let [tw, th] = tex.size().map(|v| v as f32);
                            let (iw, ih) = (image_rect.width(), image_rect.height());
                            let scale = (iw / tw).max(ih / th);
                            let (uw, uh) = ((iw / (tw * scale)).min(1.0), (ih / (th * scale)).min(1.0));
                            let uv = Rect::from_center_size(Pos2::new(0.5, 0.5), Vec2::new(uw, uh));
                            egui::Image::new((tex.id(), image_rect.size())).uv(uv).corner_radius(7.0).paint_at(ui, image_rect);
                        }
                        None => {
                            // until it comes: the file's icon
                            if let Some(icon) = file_icons.get(ui.ctx(), &row.path, row.is_dir) {
                                let r = Rect::from_center_size(image_rect.center(), Vec2::splat(40.0));
                                painter.image(icon.id(), r, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), Color32::WHITE);
                            }
                        }
                    }
                    let name_rect = Rect::from_min_max(
                        Pos2::new(tile.left() + 8.0, image_rect.bottom() + 4.0),
                        Pos2::new(tile.right() - 8.0, tile.bottom() - 4.0),
                    );
                    let mut job = egui::text::LayoutJob::simple_singleline(
                        name.to_string(),
                        FontId::proportional(12.5),
                        if is_sel { p.text } else { p.text2 },
                    );
                    job.wrap = egui::text::TextWrapping::truncate_at_width(name_rect.width());
                    let galley = ui.fonts_mut(|f| f.layout_job(job));
                    painter.galley(Pos2::new(name_rect.left(), name_rect.center().y - galley.size().y / 2.0), galley, p.text2);
                    let resp = resp.on_hover_text(crate::away::with_letter(&row.path));
                    if resp.drag_started() {
                        dragged = Some(i);
                    } else if resp.secondary_clicked() {
                        menu_for = Some(i);
                    } else if resp.double_clicked() {
                        clicked = Some((i, true));
                    } else if resp.clicked() {
                        clicked = Some((i, false));
                    }
                }
                }
            }
        });
        // only the tiles on screen now are fetched
        self.thumbs.end_frame();
        self.selected_rect = selected_rect;
        self.scroll_offset = out.state.clamped_offset().y;
        self.view_height = out.inner_rect.height();
        self.after_list(ctx, clicked, dragged, menu_for);
    }

    /// While document contents are still being indexed: an offer to look in
    /// the ones not read yet, then its progress, then what it found.
    fn scan_strip(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let words = !highlight_needles(&self.query).is_empty();
        let indexing = self.status.as_ref().map(|s| &s.content).filter(|c| content_active(c) && c.queued > 0);
        if self.recent_mode || !words || (indexing.is_none() && self.scan.is_none()) {
            return;
        }
        let (text, action): (String, Option<&str>) = match &self.scan {
            None => {
                let c = indexing.expect("indexing");
                let all = c.done + c.queued;
                let pct = (c.done * 100).checked_div(all).unwrap_or(0);
                (
                    trf!("Document contents are {pct}% indexed, so some may not be found yet.", pct),
                    Some(tr("Search them too")),
                )
            }
            Some(s) if s.running => (
                if s.total == 0 {
                    tr("Looking in the documents not indexed yet…").to_string()
                } else {
                    trf!("Looking in {looked} of {total} documents not indexed yet…", looked = shell::count(s.looked), total = shell::count(s.total))
                },
                Some(tr("Stop")),
            ),
            Some(s) => (
                crate::trn!(
                    "Looked in {n} document not indexed yet: {found} more found.|Looked in {n} documents not indexed yet: {found} more found.",
                    s.looked,
                    found = shell::count(s.found)
                ),
                None,
            ),
        };
        ui.add_space(10.0);
        let mut clicked = false;
        Frame::new()
            .fill(p.surface)
            .stroke(Stroke::new(1.0, p.border))
            .corner_radius(10.0)
            .inner_margin(Margin { left: 14, right: 8, top: 6, bottom: 6 })
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    if self.scan.as_ref().is_some_and(|s| s.running) {
                        ui.add(egui::Spinner::new().size(14.0).color(p.accent));
                        ui.add_space(4.0);
                    } else {
                        let (r, _) = ui.allocate_exact_size(Vec2::splat(16.0), Sense::hover());
                        crate::icons::paint(ui.painter(), r, Icon::Document, p.text3);
                        ui.add_space(4.0);
                    }
                    ui.label(egui::RichText::new(&text).size(12.5).color(p.text2));
                    if let Some(a) = action {
                        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                            let b = egui::Button::new(egui::RichText::new(a).size(12.5).family(semibold()).color(p.accent))
                                .fill(Color32::TRANSPARENT)
                                .stroke(Stroke::new(1.0, p.accent.gamma_multiply(0.5)))
                                .corner_radius(8.0);
                            if ui.add(b).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                                clicked = true;
                            }
                        });
                    }
                });
            });
        if clicked {
            match &mut self.scan {
                None => {
                    // with the filter tab, as the search itself
                    let query = self.effective_query().0;
                    self.scan = Some(Scan { generation: self.generation, query: query.clone(), looked: 0, total: 0, found: 0, running: true });
                    self.searcher.scan(crate::searcher::ScanJob { generation: self.generation, query, skip: 0 });
                }
                Some(s) => s.running = false, // Stop: the next step is simply not asked for
            }
            self.focus_search = true;
        }
    }

    /// A new version, shown big above the results until it is installed or
    /// put off for a week. Its button opens whereti.com, where it is
    /// downloaded: the app itself downloads and installs nothing.
    fn update_banner(&mut self, ui: &mut egui::Ui, p: &Palette) {
        if !self.updater.banner(self.settings.updates) {
            return;
        }
        let Some(offer) = self.updater.offer() else { return };
        let title = trf!("whereti {version} is out", version = offer.version);
        let text = if offer.notes.is_empty() {
            tr("New features and fixes. Download it from whereti.com: your settings and index stay as they are.").to_string()
        } else {
            offer.notes.clone()
        };
        ui.add_space(12.0);
        let (mut open, mut later) = (false, false);
        Frame::new()
            .fill(p.accent_soft)
            .stroke(Stroke::new(1.0, p.accent.gamma_multiply(0.45)))
            .corner_radius(14.0)
            .inner_margin(Margin { left: 16, right: 14, top: 14, bottom: 14 })
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    // the badge
                    let (badge, _) = ui.allocate_exact_size(Vec2::splat(40.0), Sense::hover());
                    ui.painter().circle_filled(badge.center(), 20.0, p.accent);
                    crate::icons::paint(ui.painter(), badge.shrink(10.0), Icon::Sparkle, Color32::WHITE);
                    ui.add_space(12.0);
                    let buttons_w = 280.0;
                    let text_w = (ui.available_width() - buttons_w).max(160.0);
                    ui.vertical(|ui| {
                        ui.set_width(text_w);
                        ui.label(egui::RichText::new(&title).size(15.5).family(semibold()).color(p.text));
                        ui.add_space(2.0);
                        ui.add(egui::Label::new(egui::RichText::new(&text).size(12.5).color(p.text2)).wrap());
                    });
                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        let primary = ui
                            .add(
                                egui::Button::new(egui::RichText::new(tr("Get the latest version")).size(14.0).family(semibold()).color(p.on_accent))
                                    .fill(p.accent)
                                    .corner_radius(10.0)
                                    .min_size(Vec2::new(0.0, 36.0)),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(crate::links::DOWNLOAD);
                        open = primary.clicked();
                        // an important fix does not wait a week
                        if !offer.important {
                            let quiet = ui
                                .add(
                                    egui::Button::new(egui::RichText::new(tr("In a week")).size(13.5).color(p.text2))
                                        .fill(Color32::TRANSPARENT)
                                        .stroke(Stroke::NONE)
                                        .min_size(Vec2::new(0.0, 36.0)),
                                )
                                .on_hover_cursor(egui::CursorIcon::PointingHand);
                            later = quiet.clicked();
                        }
                    });
                });
            });
        ui.add_space(4.0);
        if open {
            self.open_changes();
        }
        if later {
            self.updater.later();
        }
    }

    /// The download on whereti.com, with what is new: always that address,
    /// never one from latest.json.
    pub(crate) fn open_changes(&mut self) {
        if let Err(e) = crate::shell::open(crate::links::DOWNLOAD) {
            self.flash(e);
        }
    }

    /// A drive connected for the first time since whereti was set up is not
    /// read until the user says: asked here, once (Settings can change it).
    fn drive_banner(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let Some(d) = self
            .status
            .as_ref()
            .and_then(|s| s.drives.iter().find(|d| d.connected && d.choice == whereti_ipc::DriveChoice::Ask))
            .cloned()
        else {
            return;
        };
        let name = drive_name(&d);
        ui.add_space(12.0);
        let mut answer = None;
        Frame::new()
            .fill(p.accent_soft)
            .stroke(Stroke::new(1.0, p.accent.gamma_multiply(0.45)))
            .corner_radius(14.0)
            .inner_margin(Margin { left: 16, right: 14, top: 14, bottom: 14 })
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let (badge, _) = ui.allocate_exact_size(Vec2::splat(40.0), Sense::hover());
                    ui.painter().circle_filled(badge.center(), 20.0, p.accent);
                    crate::icons::paint(ui.painter(), badge.shrink(10.0), Icon::Plug, Color32::WHITE);
                    ui.add_space(12.0);
                    let buttons_w = 260.0;
                    let text_w = (ui.available_width() - buttons_w).max(160.0);
                    ui.vertical(|ui| {
                        ui.set_width(text_w);
                        ui.label(egui::RichText::new(trf!("New drive: {name}", name)).size(15.5).family(semibold()).color(p.text));
                        ui.add_space(2.0);
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(tr(
                                    "Search its files too? A backup drive you connect only now and then can be left out. You can change it in Settings, Search.",
                                ))
                                .size(12.5)
                                .color(p.text2),
                            )
                            .wrap(),
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        let primary = ui
                            .add(
                                egui::Button::new(egui::RichText::new(tr("Search it")).size(14.0).family(semibold()).color(p.on_accent))
                                    .fill(p.accent)
                                    .corner_radius(10.0)
                                    .min_size(Vec2::new(0.0, 36.0)),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                        if primary.clicked() {
                            answer = Some(true);
                        }
                        let quiet = ui
                            .add(
                                egui::Button::new(egui::RichText::new(tr("Leave it out")).size(13.5).color(p.text2))
                                    .fill(Color32::TRANSPARENT)
                                    .stroke(Stroke::NONE)
                                    .min_size(Vec2::new(0.0, 36.0)),
                            )
                            .on_hover_cursor(egui::CursorIcon::PointingHand);
                        if quiet.clicked() {
                            answer = Some(false);
                        }
                    });
                });
            });
        ui.add_space(4.0);
        if let Some(search) = answer {
            self.set_drive(d.serial, search);
        }
    }

    /// Search a drive or leave it out; shown at once, before the service's
    /// next status says so.
    pub(crate) fn set_drive(&mut self, serial: u32, search: bool) {
        self.searcher.set_drive(serial, search);
        if let Some(d) = self.status.as_mut().and_then(|s| s.drives.iter_mut().find(|d| d.serial == serial)) {
            d.choice = if search { whereti_ipc::DriveChoice::Search } else { whereti_ipc::DriveChoice::LeaveOut };
        }
    }

    /// "ON THE NETWORK · 12", or the drives only this account sees,
    /// "GOOGLE DRIVE (G:) · 12", or both.
    fn network_section_label(&self, start: usize) -> String {
        let end = self.content_start.unwrap_or(self.rows.len());
        let rows = &self.rows[start.min(end)..end];
        let own = crate::network::own_drives();
        let on = |root: &str, path: &str| path.get(..root.len()).is_some_and(|p| p.eq_ignore_ascii_case(root));
        let names: Vec<String> =
            own.iter().filter(|d| rows.iter().any(|r| on(&d.root, &r.path))).map(|d| d.name.to_uppercase()).collect();
        let network = rows.iter().any(|r| !own.iter().any(|d| on(&d.root, &r.path)));
        let n = rows.len() as u64;
        match (names.is_empty(), network) {
            (false, false) => format!("{} · {n}", names.join(", ")),
            (false, true) => format!("{} · {}", names.join(", "), trn!("ON THE NETWORK · {n}|ON THE NETWORK · {n}", n)),
            _ => trn!("ON THE NETWORK · {n}|ON THE NETWORK · {n}", n),
        }
    }

    /// "GĂSIT ÎN CONȚINUT · 12" (+ indexing progress while it runs).
    fn content_section_label(&self) -> String {
        // the content rows only, not those close in meaning after them
        let end = self.meaning_start.unwrap_or(self.rows.len());
        let shown = self.content_start.map_or(0, |s| end.saturating_sub(s)) as u64;
        let mut label = trf!("FOUND IN CONTENTS · {count}", count = shell::count(shown));
        if let Some(c) = self.status.as_ref().map(|s| &s.content) {
            if content_active(c) {
                label.push_str(&trf!("   ·   indexing, {progress}", progress = content_progress(c, self.eta.left(c))));
            }
        }
        label
    }

    fn status_bar(&mut self, ui: &mut egui::Ui, p: &Palette) {
        let rect = ui.max_rect();
        ui.painter().hline(rect.x_range(), rect.top(), Stroke::new(1.0, p.border));
        let font = FontId::proportional(12.0);
        let width = |ui: &egui::Ui, t: &str| ui.fonts_mut(|f| f.layout_no_wrap(t.to_string(), font.clone(), p.text).size().x);

        // Right: the index state. It always gets its room first.
        let (dot, state) = match (&self.offline, &self.status) {
            (Some(_), _) => (p.error, tr("the service is not running").to_string()),
            (None, Some(s)) if s.state == "ready" && content_active(&s.content) => (
                p.warn,
                trn!("{n} file · contents {progress}|{n} files · contents {progress}", s.entries, progress = content_progress(&s.content, self.eta.left(&s.content))),
            ),
            (None, Some(s)) if s.state == "ready" => (p.ok, trn!("{n} file indexed · up to date|{n} files indexed · up to date", s.entries)),
            (None, Some(s)) => (p.warn, trn!("{n} file · {state}|{n} files · {state}", s.entries, state = state_ro(&s.state))),
            (None, None) => (p.text3, tr("connecting…").to_string()),
        };
        let right_w = width(ui, &state) + 14.0 + 16.0;

        // Left: a message, or the longest set of hints that still fits.
        let room = rect.width() - right_w - 14.0 - 24.0;
        let mut left: Option<(String, Color32)> = None;
        let mut update_link = false;
        if let Some(o) = self.updater.offer() {
            // the line instead of the banner, and like it only while checking is on
            if self.settings.updates && self.shown_message().is_none() && self.page == Page::Search && !self.updater.banner(true) {
                left = Some((trf!("whereti {version} is out · Get the latest version", version = o.version), p.accent));
                update_link = true;
            }
        }
        if !self.picked.is_empty() && self.page == Page::Search {
            update_link = false;
            left = Some((trn!("{n} result selected|{n} results selected", self.picked.len()), p.text2));
        }
        if let Some(msg) = self.shown_message() {
            left = Some((msg.to_string(), p.warn));
            ui.ctx().request_repaint_after(Duration::from_secs(1));
        }
        if left.is_none() && self.offline.is_none() && self.page == Page::Search {
            let ms = format!("{:.0} ms", self.round_trip.as_secs_f64() * 1000.0);
            let options = [
                trf!("{ms}  ·  Enter opens  ·  Ctrl+Enter shows in Explorer  ·  right-click for the menu  ·  drag into any app", ms),
                trf!("{ms}  ·  Enter opens  ·  Ctrl+Enter shows in Explorer  ·  right-click for the menu", ms),
                trf!("{ms}  ·  Enter opens  ·  Ctrl+Enter shows in Explorer", ms),
                ms,
            ];
            left = options.into_iter().find(|t| width(ui, t) <= room).map(|t| (t, p.text3));
        }

        let y = rect.center().y + 1.0;
        let painter = ui.painter();
        if let Some((text, color)) = left {
            // a long message is cut rather than drawn under the state
            let job = LayoutJob {
                wrap: egui::text::TextWrapping { max_width: room.max(0.0), max_rows: 1, break_anywhere: true, overflow_character: Some('…') },
                ..LayoutJob::simple_singleline(text, font.clone(), color)
            };
            let g = ui.fonts_mut(|f| f.layout_job(job));
            let at = Pos2::new(rect.left() + 14.0, y - g.size().y / 2.0);
            let hit = egui::Rect::from_min_size(at, g.size()).expand(4.0);
            painter.galley(at, g, color);
            if update_link {
                let r = ui.interact(hit, ui.scope_id().with("update-link"), egui::Sense::click());
                r.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Link, true, tr("Get the latest version")));
                if r.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    self.open_changes();
                }
            }
        }
        let painter = ui.painter();
        let x = rect.right() - 14.0;
        painter.text(Pos2::new(x, y), Align2::RIGHT_CENTER, &state, font.clone(), p.text2);
        painter.circle_filled(Pos2::new(x - width(ui, &state) - 9.0, y), 3.5, dot);
    }
}

impl eframe::App for WheretiApp {
    /// Runs even while the window is hidden (tray, hotkey, second launch).
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        if self.hwnd.is_none() {
            // before eframe shows it: where it was last time
            self.hwnd = crate::win::hwnd(frame);
            if let (Some(hwnd), Some(place)) = (self.hwnd, self.settings.window) {
                self.maximize = crate::win::put(hwnd, place) && place.maximized;
                // (started in the tray: when it is shown, not before)
                if self.maximize && !self.hide_at_start {
                    self.maximize = false;
                    ctx.send_viewport_cmd(ViewportCommand::Maximized(true));
                }
            }
        }
        self.keep_hidden_at_start(ctx, frame);
        if Requests::take(&self.requests.quit) {
            if self.visible && self.page == Page::Welcome {
                crate::welcome::seen(self);
            }
            if self.visible {
                self.remember_place();
            }
            self.quitting = true;
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
        if Requests::take(&self.requests.show) {
            self.show(ctx);
        }
        if Requests::take(&self.requests.toggle) {
            let from = self.requests.from.swap(0, std::sync::atomic::Ordering::SeqCst);
            // open but behind another window (or minimized): bring it to the
            // front instead of hiding it
            let in_front = self.hwnd.is_none_or(|h| h.0 as isize == from);
            if self.visible && in_front {
                self.hide(ctx);
            } else {
                self.show(ctx);
                self.file_dialog = crate::win::file_dialog(from);
            }
        }
        self.apply_updates();
        self.take_finished(ctx);
        self.check_after_menu(ctx);
        // Enter pressed while the search was on its way: done once its rows
        // are here; dropped if the user typed on (or the typing changed nothing)
        if let Some((reveal, target)) = self.pending_open {
            if self.generation != target {
                self.pending_open = None;
            } else if self.rows_generation == target {
                self.pending_open = None;
                if self.visible && self.page == Page::Search && self.renaming.is_none() && self.confirm_delete.is_none() {
                    self.open_selected(ctx, reveal);
                }
            }
        }
        self.updater.tick(self.settings.updates, ctx);
        self.load_cjk_fonts(ctx);
        // Hidden: ask once at start (started with --hidden), then only while indexing.
        let indexing = self.status.as_ref().and_then(indexing_fraction).is_some();
        if !self.visible && (indexing || (self.status.is_none() && self.offline.is_none())) {
            if self.last_status_ask.elapsed() >= STATUS_HIDDEN_EVERY {
                self.searcher.ask_status();
                self.last_status_ask = Instant::now();
            }
            ctx.request_repaint_after(STATUS_HIDDEN_EVERY);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        // The close button hides the window to the tray; "Ieșire" really quits.
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting && self.tray.is_some() {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            self.hide(&ctx);
            return;
        }
        // Poll the service only while the window is shown: hidden, the app
        // must not wake up at all. Minimized is as good as hidden (and a
        // focused search box would go on blinking its cursor).
        let minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        if minimized != self.minimized {
            self.minimized = minimized;
            if !minimized {
                self.focus_search |= self.page == Page::Search;
            } else if let Some(id) = self.search_id {
                ctx.memory_mut(|m| m.surrender_focus(id));
            }
        }
        if self.visible && !minimized {
            if self.last_status_ask.elapsed() >= STATUS_EVERY {
                self.searcher.ask_status();
                self.last_status_ask = Instant::now();
            }
            ctx.request_repaint_after(STATUS_EVERY);
        }
        let p = Palette::of(&ctx, self.accent);
        // the "?" panel floats above everything (placed under last frame's search field)
        self.help_panel(&ctx, &p);

        // Title bar in our colours, refreshed when the theme changes.
        if self.styled_theme != Some(ctx.theme()) {
            if let Some(hwnd) = self.hwnd {
                crate::win::style_frame(hwnd, p.dark, p.bg, p.text2, p.border);
                self.styled_theme = Some(ctx.theme());
            }
        }
        self.handle_keys(&ctx);
        self.rename_box(&ctx, &p);
        self.confirm_delete_box(&ctx, &p);
        self.file_icons.begin_frame();

        egui::Panel::bottom("status")
            .frame(Frame::NONE.fill(p.bg))
            .exact_size(32.0)
            .show_separator_line(false)
            .resizable(false)
            .show(ui, |ui| self.status_bar(ui, &p));
        egui::Panel::top("search")
            .frame(Frame::NONE.fill(p.bg).inner_margin(Margin { left: 20, right: 20, top: 16, bottom: 0 }))
            .show_separator_line(false)
            .resizable(false)
            .show(ui, |ui| {
                self.search_card(ui, &p);
                ui.add_space(14.0);
                if self.page == Page::Search {
                    self.filter_chips(ui, &p);
                } else {
                    ui.add_space(4.0);
                }
            });
        let show_preview =
            self.page == Page::Search && self.preview.open && self.offline.is_none() && !self.rows.is_empty();
        if show_preview {
            let file = if self.is_launch(self.selected) { None } else { self.rows.get(self.selected) };
        self.preview.select(file);
            // and what the service read from it (photos, music, documents)
            if let Some(f) = file.filter(|f| !f.is_dir) {
                if self.file_info.0.as_deref() != Some(f.path.as_str()) {
                    self.file_info.0 = Some(f.path.clone());
                    self.searcher.file_info(f.path.clone());
                }
            }
            let needles = highlight_needles(&self.query);
            let width = ctx.content_rect().width();
            egui::Panel::right("preview")
                .frame(Frame::NONE.fill(p.bg).inner_margin(Margin { left: 16, right: 20, top: 12, bottom: 12 }))
                .resizable(true)
                .show_separator_line(false)
                .default_size((width * 0.42).clamp(320.0, 640.0))
                .size_range(280.0..=(width * 0.7).max(300.0))
                .show(ui, |ui| {
                    // our own fine divider instead of egui's heavier one
                    let r = ui.max_rect();
                    ui.painter().vline(r.left() - 16.0, r.y_range().expand(12.0), Stroke::new(1.0, p.line));
                    let row = if self.is_launch(self.selected) { None } else { self.rows.get(self.selected) };
                    let info = row.and_then(|r| self.file_info.1.as_ref().filter(|(p, _)| p == &r.path).map(|(_, i)| i.clone()));
                    let reading_done = self.status.as_ref().is_some_and(|s| s.content.queued == 0 && s.content.state == "ready");
                    self.preview.show(ui, &p, row, &mut self.file_icons, &needles, self.tz, info.as_ref(), reading_done)
                });
            if std::mem::take(&mut self.preview.choose_folders) {
                self.settings.section = crate::settings::Section::Search;
                self.page = Page::Settings;
                self.searcher.ask_config();
            }
        }
        egui::CentralPanel::default()
            .frame(Frame::NONE.fill(p.bg).inner_margin(Margin { left: 12, right: 12, top: 0, bottom: 0 }))
            .show(ui, |ui| match self.page {
                Page::Search => self.results(ui, &ctx, &p),
                Page::Settings => crate::settings::show(self, ui, &p),
                Page::Welcome => crate::welcome::show(self, ui, &p),
            });
        // no grid this frame: no thumbnails fetched for it
        self.thumbs.after_frame();
        // the welcome page left another way (the settings, the "?" panel)
        if self.page != Page::Welcome {
            crate::welcome::seen(self);
        }
        // the preview or a snippet may have just read such text
        self.load_cjk_fonts(&ctx);
    }
}

/// "Backup (E:)", or "E:" for a drive without a name.
pub(crate) fn drive_label(d: &whereti_ipc::DriveEntry) -> String {
    if d.label.is_empty() { format!("{}:", d.letter) } else { format!("{} ({}:)", d.label, d.letter) }
}

/// "Backup (E:) · 14 TB", or "E: · 14 TB" for a drive without a name.
pub(crate) fn drive_name(d: &whereti_ipc::DriveEntry) -> String {
    let name = drive_label(d);
    if d.size > 0 {
        format!("{name} · {}", crate::shell::size(d.size))
    } else {
        name
    }
}

pub(crate) fn state_ro(state: &str) -> String {
    match state {
        "ready" => tr("up to date").into(),
        "loading" => tr("loading the index").into(),
        "indexing" => tr("building the index").into(),
        s if s.starts_with("indexing ") => {
            let drive = s.trim_start_matches("indexing ").split_whitespace().next().unwrap_or("");
            trf!("reading the file names on {drive}", drive)
        }
        "catching up" => tr("catching up").into(),
        "reindexing" => tr("rebuilding the index").into(),
        s if s.starts_with("rescanning ") => {
            let drives = s.trim_start_matches("rescanning ");
            trf!("checking {drives} again", drives)
        }
        s => s.to_string(),
    }
}

/// "1.234 din 5.678 documente (22%) · ~3 min rămase"
pub(crate) fn content_progress(c: &whereti_ipc::ContentStatus, left: Option<Duration>) -> String {
    let all = c.done + c.queued;
    let pct = (c.done * 100).checked_div(all).unwrap_or(100);
    let mut s = trn!("{done} of {n} document ({pct}%)|{done} of {n} documents ({pct}%)", all, done = shell::count(c.done), pct);
    if let Some(d) = left.filter(|_| c.state == "indexing") {
        s.push_str(&format!(" · {}", time_left(d)));
    }
    s.push_str(pause_note(c));
    s
}

/// "~40 s rămase", "~3 min rămase", "~2 h 10 min rămase"
pub(crate) fn time_left(d: Duration) -> String {
    let secs = d.as_secs();
    if secs < 60 {
        trf!("~{secs} s left", secs = secs.max(5).div_ceil(5) * 5)
    } else if secs < 3600 {
        trf!("~{mins} min left", mins = secs.div_ceil(60))
    } else {
        trf!("~{hours} h {mins} min left", hours = secs / 3600, mins = (secs % 3600) / 60)
    }
}

/// How far indexing is, if something is being indexed (0.0–1.0).
fn indexing_fraction(s: &StatusReply) -> Option<f32> {
    if let Some(f) = names_progress(&s.state) {
        return Some(f);
    }
    if s.state == "reindexing" {
        return Some(0.0);
    }
    let c = &s.content;
    (content_active(c) && c.done + c.queued > 0).then(|| c.done as f32 / (c.done + c.queued) as f32)
}

/// "indexing C: 1/2" → how far the first build is (drives done / all).
pub(crate) fn names_progress(state: &str) -> Option<f32> {
    let rest = state.strip_prefix("indexing")?;
    let Some((k, n)) = rest.rsplit(' ').next().and_then(|t| t.split_once('/')) else { return Some(0.0) };
    let (k, n): (f32, f32) = (k.parse().ok()?, n.parse().ok()?);
    Some(((k - 1.0) / n.max(1.0)).clamp(0.0, 1.0))
}

/// Indexing, or paused in the middle of it.
pub(crate) fn content_active(c: &whereti_ipc::ContentStatus) -> bool {
    c.state == "indexing" || c.state.starts_with("paused")
}

/// "în pauză (pe baterie)" for a paused state, else empty.
pub(crate) fn pause_note(c: &whereti_ipc::ContentStatus) -> &'static str {
    match c.state.as_str() {
        "paused: battery" => tr(" · paused: on battery"),
        "paused: fullscreen" => tr(" · paused: a game or presentation is running"),
        "paused: busy" => tr(" · paused: the processor is busy"),
        _ => "",
    }
}

/// Measures the content indexing speed over the current round.
#[derive(Default)]
pub(crate) struct Eta {
    start: Option<(Instant, u64)>,
}

impl Eta {
    fn sample(&mut self, c: &whereti_ipc::ContentStatus) {
        match self.start {
            // a pause resets the measurement: the speed before it says little after
            _ if c.state != "indexing" => self.start = None,
            // a new round starts counting from 0 again
            Some((_, d0)) if c.done < d0 => self.start = Some((Instant::now(), c.done)),
            None => self.start = Some((Instant::now(), c.done)),
            _ => {}
        }
    }

    /// Time left, once there is enough to measure (10 s and 3 documents).
    pub(crate) fn left(&self, c: &whereti_ipc::ContentStatus) -> Option<Duration> {
        let (t0, d0) = self.start?;
        let (elapsed, done) = (t0.elapsed().as_secs_f64(), c.done.saturating_sub(d0));
        if c.state != "indexing" || elapsed < 10.0 || done < 3 {
            return None;
        }
        Some(Duration::from_secs_f64(c.queued as f64 * elapsed / done as f64))
    }
}

/// The header between name results and content results: a small label and
/// a hairline running to the right edge.
fn paint_section(ui: &egui::Ui, p: &Palette, rect: Rect, label: &str) {
    let painter = ui.painter_at(rect);
    let y = rect.bottom() - 16.0;
    let g = painter.layout_no_wrap(label.to_string(), FontId::new(11.0, semibold()), p.accent);
    let x = rect.left() + 12.0;
    painter.galley(Pos2::new(x, y - g.size().y / 2.0), g.clone(), p.accent);
    painter.hline((x + g.size().x + 10.0)..=(rect.right() - 12.0), y, Stroke::new(1.0, p.line));
}

pub(crate) fn semibold() -> FontFamily {
    FontFamily::Name("semibold".into())
}

pub(crate) fn medium() -> FontFamily {
    FontFamily::Name("medium".into())
}

// ---------------------------------------------------------------- widgets

#[derive(Clone, Copy)]
pub(crate) enum IconKind {
    Gear,
    Close,
    Back,
    Preview,
    Help,
}

/// A 32×32 icon button with a line icon; tinted when active.
pub(crate) fn icon_button(ui: &mut egui::Ui, p: &Palette, kind: IconKind, active: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(32.0), Sense::click());
    // what a screen reader says for it
    let name = match kind {
        IconKind::Gear => tr("Settings (Ctrl+,)"),
        IconKind::Close => tr("Clear (Esc)"),
        IconKind::Back => tr("Back (Esc)"),
        IconKind::Preview => tr("Preview"),
        IconKind::Help => tr("Search commands (F1)"),
    };
    let enabled = ui.is_enabled();
    match kind {
        IconKind::Preview | IconKind::Help => {
            resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, enabled, active, name))
        }
        _ => resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, name)),
    }
    let painter = ui.painter();
    if active {
        painter.rect_filled(rect, 8.0, p.accent_soft);
    } else if resp.hovered() {
        painter.rect_filled(rect, 8.0, p.hover);
    }
    let col = if active {
        p.accent
    } else if resp.hovered() {
        p.text
    } else {
        p.text2
    };
    let icon = match kind {
        IconKind::Gear => Icon::Settings,
        IconKind::Close => Icon::Close,
        IconKind::Back => Icon::Back,
        IconKind::Preview => Icon::Panel,
        IconKind::Help => Icon::Help,
    };
    let size = if matches!(kind, IconKind::Close) { 16.0 } else { 19.0 };
    icons::paint(painter, Rect::from_center_size(rect.center(), Vec2::splat(size)), icon, col);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// A filter tab: text, and a thin accent underline when chosen.
fn tab(ui: &mut egui::Ui, p: &Palette, text: &str, selected: bool) -> egui::Response {
    let font = FontId::new(13.5, if selected { semibold() } else { medium() });
    let galley = ui.painter().layout_no_wrap(text.to_string(), font, p.text);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(galley.size().x, 34.0), Sense::click());
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::Tab, true, selected, text));
    let color = if selected || resp.hovered() { p.text } else { p.text2 };
    ui.painter().galley(Pos2::new(rect.left(), rect.top() + 6.0), galley, color);
    if selected {
        let bar = Rect::from_min_max(Pos2::new(rect.left() - 2.0, rect.bottom() - 2.0), Pos2::new(rect.right() + 2.0, rect.bottom() + 0.5));
        ui.painter().rect_filled(bar, 1.5, p.accent);
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// A rounded pill with a hairline; tinted when selected (settings, examples).
pub(crate) fn chip(ui: &mut egui::Ui, p: &Palette, text: &str, selected: bool) -> egui::Response {
    let font = FontId::new(13.0, medium());
    let galley = ui.painter().layout_no_wrap(text.to_string(), font, p.text2);
    let size = Vec2::new(galley.size().x + 24.0, 30.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, true, selected, text));
    let painter = ui.painter();
    let (fill, stroke, color) = if selected {
        (p.accent_soft, Stroke::new(1.0, theme::with_alpha(p.accent, 0.55)), p.accent)
    } else if resp.hovered() {
        (p.hover, Stroke::new(1.0, p.border), p.text)
    } else {
        (p.surface, Stroke::new(1.0, p.border), p.text2)
    };
    painter.rect(rect, 8.0, fill, stroke, egui::StrokeKind::Inside);
    painter.galley(rect.center() - galley.size() / 2.0, galley, color);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// A past search: its text, and a small × that forgets it. `Some(true)`:
/// search it again; `Some(false)`: the × was clicked.
fn past_chip(ui: &mut egui::Ui, p: &Palette, shown: &str, query: &str) -> Option<bool> {
    let font = FontId::new(13.0, medium());
    let galley = ui.painter().layout_no_wrap(shown.to_string(), font, p.text2);
    let size = Vec2::new(galley.size().x + 44.0, 30.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, query));
    let x_rect = Rect::from_center_size(Pos2::new(rect.right() - 15.0, rect.center().y), Vec2::splat(18.0));
    let x_resp = ui.interact(x_rect, resp.id.with("x"), Sense::click());
    let x_label = trf!("Forget “{search}”", search = query);
    x_resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &x_label));
    let painter = ui.painter();
    let (fill, color) = if resp.hovered() || x_resp.hovered() { (p.hover, p.text) } else { (p.surface, p.text2) };
    painter.rect(rect, 8.0, fill, Stroke::new(1.0, p.border), egui::StrokeKind::Inside);
    painter.galley(Pos2::new(rect.left() + 12.0, rect.center().y - galley.size().y / 2.0), galley, color);
    if x_resp.hovered() {
        painter.circle_filled(x_rect.center(), 9.0, theme::with_alpha(p.text3, 0.18));
    }
    icons::paint(painter, x_rect.shrink(4.0), Icon::Close, if x_resp.hovered() { p.text } else { p.text3 });
    if x_resp.on_hover_text(&x_label).clicked() {
        return Some(false);
    }
    resp.on_hover_text(query).on_hover_cursor(egui::CursorIcon::PointingHand).clicked().then_some(true)
}

/// "Ctrl+Shift+Space" drawn as small key caps with a hairline.
pub(crate) fn key_hint(ui: &mut egui::Ui, p: &Palette, keys: &str) {
    for part in keys.split('+').rev() {
        let galley = ui.painter().layout_no_wrap(part.to_string(), FontId::new(11.0, medium()), p.text3);
        let size = Vec2::new(galley.size().x + 12.0, 21.0);
        let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
        ui.painter().rect(rect, 5.0, p.bg, Stroke::new(1.0, p.border), egui::StrokeKind::Inside);
        // a slightly heavier bottom edge, like a real key
        ui.painter().hline(rect.x_range().shrink(3.0), rect.bottom() - 0.5, Stroke::new(1.0, p.border));
        ui.painter().galley(rect.center() - galley.size() / 2.0, galley, p.text3);
        ui.add_space(3.0);
    }
}

/// Centered icon, title, text and optional example chips (returns the clicked one).
/// The name of an order in the menu above the results.
fn order_label(o: Sort) -> &'static str {
    match o {
        Sort::Relevance => tr("Best match"),
        Sort::Modified => tr("Newest first"),
        Sort::Size => tr("Largest first"),
        Sort::Name => tr("By name"),
    }
}

/// Rows that come after the names (from contents, from network folders)
/// in the order picked; by relevance they stay as they came, best first.
fn sort_rows(rows: &mut [Row], order: Sort) {
    match order {
        Sort::Relevance => {}
        Sort::Modified => rows.sort_by_key(|r| std::cmp::Reverse(r.modified)),
        Sort::Size => rows.sort_by_key(|r| std::cmp::Reverse(r.size)),
        Sort::Name => rows.sort_by_cached_key(|r| r.path.rsplit('\\').next().unwrap_or(&r.path).to_lowercase()),
    }
}

fn empty_state(
    ui: &mut egui::Ui,
    p: &Palette,
    icon: Icon,
    tint: Color32,
    title: &str,
    sub: &str,
    examples: &[&'static str],
) -> Option<&'static str> {
    let mut picked = None;
    ui.add_space((ui.available_height() * 0.18).min(90.0));
    ui.vertical_centered(|ui| {
        let (r, _) = ui.allocate_exact_size(Vec2::splat(64.0), Sense::hover());
        ui.painter().circle_filled(r.center(), 30.0, theme::with_alpha(tint, 0.07));
        ui.painter().circle_stroke(r.center(), 30.0, Stroke::new(1.0, theme::with_alpha(tint, 0.25)));
        icons::paint(ui.painter(), Rect::from_center_size(r.center(), Vec2::splat(28.0)), icon, tint);
        ui.add_space(14.0);
        ui.label(egui::RichText::new(title).size(19.0).family(FontFamily::Name("display".into())).color(p.text));
        ui.add_space(4.0);
        ui.label(egui::RichText::new(sub).size(13.0).color(p.text2));
        if !examples.is_empty() {
            ui.add_space(12.0);
            let width: f32 = examples.iter().map(|e| e.len() as f32 * 7.5 + 32.0).sum();
            ui.horizontal(|ui| {
                ui.add_space(((ui.available_width() - width) / 2.0).max(0.0));
                ui.spacing_mut().item_spacing.x = 6.0;
                for e in examples {
                    if chip(ui, p, e, false).clicked() {
                        picked = Some(*e);
                    }
                }
            });
        }
    });
    picked
}

// ---------------------------------------------------------------- rows

impl WheretiApp {
    /// The "?" panel under the search field: what can be typed, in three
    /// groups, each with an example that is typed and searched on a click.
    fn help_panel(&mut self, ctx: &egui::Context, p: &Palette) {
        // only over the search page: leaving it (Settings) closes the panel
        if self.page != Page::Search {
            self.help_open = false;
        }
        if !self.help_open || self.search_rect == Rect::NOTHING {
            return;
        }
        // examples with words are in the user's language; commands are not
        let groups: [(&str, Vec<(String, &str)>); 4] = [
            (
                tr("Words"),
                vec![
                    (tr("report 2025").to_string(), tr("Every word, anywhere in the name")),
                    (tr("\"annual report\"").to_string(), tr("These words together, exactly as typed")),
                    (format!("{} | {}", tr("invoice"), tr("receipt")), tr("One or the other")),
                    (tr("report !draft").to_string(), tr("Leave out names with this word")),
                    ("img_????.jpg".to_string(), tr("* stands for any letters, ? for one letter")),
                ],
            ),
            (
                tr("Filters"),
                vec![
                    ("ext:pdf;docx".to_string(), tr("Only these file types")),
                    ("dm:today".to_string(), tr("Changed on a day: also yesterday, thisweek, lastmonth, 2025, 2025-03")),
                    ("dm:2025-03-01..2025-06-30".to_string(), tr("Changed between two dates")),
                    ("size:>10mb".to_string(), tr("By size: also large, huge, 1mb..5mb")),
                    (tr("folder:projects").to_string(), tr("Only folders (file: only files)")),
                    (r"path:C:\Users".to_string(), tr("Only inside a folder")),
                    ("mine:".to_string(), tr("Only your own files, without programs and system files")),
                    ("dupe: size:>100mb".to_string(), tr("Identical files: the copies you could delete to free space")),
                    ("unread:".to_string(), tr("Documents whose text could not be read")),
                ],
            ),
            (
                tr("Inside files and photos"),
                vec![
                    (tr("content:rent").to_string(), tr("Files that have the words inside")),
                    (tr("loc:italy").to_string(), tr("Photos taken in a town, region or country")),
                    (r"regex:^IMG_\d{4}".to_string(), tr("A regular expression, for experts")),
                ],
            ),
            (
                tr("Photos, music and documents"),
                vec![
                    ("taken:2025-08".to_string(), tr("Photos taken in a month, a year or between two dates")),
                    ("camera:iphone".to_string(), tr("Photos taken with this camera or phone")),
                    ("width:>4000".to_string(), tr("Pictures this wide (height: as well), in pixels")),
                    ("artist:queen".to_string(), tr("Songs by this artist (album: as well)")),
                    ("duration:>5m".to_string(), tr("Songs and videos this long: 90s, 5m, 1h")),
                    (tr("author:popescu").to_string(), tr("Word, Excel and PowerPoint files by this author")),
                ],
            ),
        ];
        let width = self.search_rect.width().min(660.0);
        let top = self.search_rect.left_bottom() + Vec2::new(0.0, 8.0);
        // always under the field: a small window scrolls instead of the
        // panel being pushed up over the field
        let max_height = (ctx.content_rect().bottom() - top.y - 16.0).max(160.0);
        let mut chosen: Option<String> = None;
        let area = egui::Area::new(egui::Id::unique("search-help"))
            .order(egui::Order::Foreground)
            .fixed_pos(top)
            .constrain(false)
            .show(ctx, |ui| {
                Frame::NONE
                    .fill(p.surface)
                    .stroke(Stroke::new(1.0, p.border))
                    .corner_radius(CornerRadius::same(12))
                    .shadow(egui::epaint::Shadow { offset: [0, 6], blur: 24, spread: 0, color: theme::with_alpha(Color32::BLACK, 0.16) })
                    .inner_margin(Margin::same(16))
                    .show(ui, |ui| {
                        ui.set_width(width - 32.0);
                        ui.label(egui::RichText::new(tr("Search commands")).size(15.0).family(semibold()).color(p.text));
                        ui.label(egui::RichText::new(tr("Click an example to try it.")).size(12.5).color(p.text2));
                        egui::ScrollArea::vertical().max_height(max_height - 80.0).auto_shrink([false, true]).show(ui, |ui| {
                        for (title, rows) in &groups {
                            ui.add_space(10.0);
                            ui.label(egui::RichText::new(title.to_uppercase()).size(11.5).family(semibold()).color(p.text3));
                            ui.add_space(2.0);
                            egui::Grid::new(("help-group", *title)).num_columns(2).spacing([14.0, 4.0]).show(ui, |ui| {
                                for (example, what) in rows {
                                    let font = FontId::monospace(12.5);
                                    let galley = ui.painter().layout_no_wrap(example.clone(), font, p.accent);
                                    let size = galley.size() + Vec2::new(16.0, 6.0);
                                    let (rect, resp) = ui.allocate_exact_size(Vec2::new(size.x.max(150.0), size.y), Sense::click());
                                    let name = example.clone();
                                    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, &name));
                                    let fill = if resp.hovered() { theme::with_alpha(p.accent, 0.16) } else { p.accent_soft };
                                    ui.painter().rect_filled(rect, 6.0, fill);
                                    ui.painter().galley(rect.left_top() + Vec2::new(8.0, 3.0), galley, p.accent);
                                    if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                                        chosen = Some(example.clone());
                                    }
                                    ui.label(egui::RichText::new(*what).size(13.0).color(p.text2));
                                    ui.end_row();
                                }
                            });
                        }
                        ui.add_space(12.0);
                        ui.label(egui::RichText::new(tr("Keys").to_uppercase()).size(11.5).family(semibold()).color(p.text3));
                        ui.add_space(2.0);
                        ui.label(
                            egui::RichText::new(tr(
                                "Enter opens · Ctrl+Enter shows in Explorer · F2 renames · Delete moves to the Recycle Bin · Ctrl+C copies the file · Ctrl+Shift+C copies its path · Ctrl+1 to Ctrl+6 pick the tab · Shift+arrows, Shift+click or Ctrl+click select several",
                            ))
                            .size(13.0)
                            .color(p.text2),
                        );
                        });
                    });
            });
        if let Some(q) = chosen {
            self.query = q;
            self.history_pos = None;
            self.page = Page::Search;
            self.help_open = false;
            self.focus_search = true;
            self.run_search();
            return;
        }
        // a click anywhere else closes it (the search field and its "?" excepted)
        let clicked_outside = ctx.input(|i| {
            i.pointer.any_pressed()
                && i.pointer.interact_pos().is_some_and(|pos| !area.response.rect.contains(pos) && !self.search_rect.contains(pos))
        });
        if clicked_outside {
            self.help_open = false;
        }
    }

}

/// A new name as Windows keeps it: no spaces around it and no dots at its
/// end ("report. " is saved as "report").
fn windows_name(typed: &str) -> &str {
    typed.trim().trim_end_matches(['.', ' '])
}

/// Windows' "Animation effects" setting (Accessibility, Visual effects).
/// Whether Delete is meant for the selected file and not for the search
/// text: the user moved in the list since they last typed, or the box is
/// empty and they did not type in it since the window came up.
fn delete_is_for_list(box_empty: bool, list_moved: bool, typed_since_shown: bool) -> bool {
    list_moved || (box_empty && !typed_since_shown)
}

/// `key` was just pressed, not held down: its repeats are taken with it and
/// count for nothing (a held Delete must not go from file to file).
fn pressed_once(i: &mut egui::InputState, key: Key) -> bool {
    let fresh = i.events.iter().any(|e| matches!(e, egui::Event::Key { key: k, pressed: true, repeat: false, .. } if *k == key));
    i.consume_key(Modifiers::NONE, key);
    fresh
}

/// Row `i` of a `dupe:` list was deleted: one copy fewer in its set, and a
/// set left with one file is no longer a set of copies, so it goes whole.
/// Returns the rows to take off (start, length) and moves the sets after
/// them up; `None` when `i` is in no set.
fn dupe_removal(sets: &mut Vec<(usize, usize)>, i: usize) -> Option<(usize, usize)> {
    let k = sets.iter().position(|&(s, n)| (s..s + n).contains(&i))?;
    let cut = if sets[k].1 <= 2 {
        let whole = sets.remove(k);
        for s in sets.iter_mut().skip(k) {
            s.0 -= whole.1;
        }
        whole
    } else {
        sets[k].1 -= 1;
        for s in sets.iter_mut().skip(k + 1) {
            s.0 -= 1;
        }
        (i, 1)
    };
    Some(cut)
}

/// "Search the documents not indexed yet" for one search.
struct Scan {
    generation: u64,
    query: String,
    looked: u64,
    total: u64,
    found: u64,
    running: bool,
}

/// An item of the results list.
#[derive(Clone, Copy)]
enum Item {
    /// A header, by its index in the labels.
    Section(usize),
    Row(usize),
}

/// An app, a Settings page or a Control Panel item: its icon, its name, and
/// what it is.
#[allow(clippy::too_many_arguments)]
fn paint_launch_row(
    ui: &egui::Ui,
    p: &Palette,
    rect: Rect,
    it: &crate::launch::Item,
    icon: Option<&egui::TextureHandle>,
    selected: bool,
    hovered: bool,
    needles: &[String],
) {
    use crate::launch::Kind;
    let painter = ui.painter_at(rect);
    let inner = rect.shrink2(Vec2::new(2.0, 2.0));
    if selected {
        painter.rect_filled(inner, 10.0, p.accent_soft);
    } else if hovered {
        painter.rect_filled(inner, 10.0, p.hover);
    }
    let tile = Rect::from_center_size(Pos2::new(inner.left() + 26.0, inner.center().y), Vec2::splat(32.0));
    match icon {
        Some(t) => {
            let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
            painter.image(t.id(), tile, uv, Color32::WHITE);
        }
        None => {
            painter.rect_filled(tile.shrink(3.0), 7.0, p.accent_soft);
            crate::icons::paint(&painter, tile.shrink(8.0), crate::icons::Icon::Settings, p.accent);
        }
    }
    let text_left = tile.right() + 14.0;
    let text_w = (inner.right() - 160.0 - text_left).max(80.0);
    let name_job = highlighted(&it.name, needles, FontId::new(14.5, medium()), p.text, p.accent, text_w);
    let name_g = ui.fonts_mut(|f| f.layout_job(name_job));
    painter.galley(Pos2::new(text_left, inner.center().y - name_g.size().y / 2.0), name_g, p.text);
    let kind = match it.kind {
        Kind::App => tr("App"),
        Kind::Setting => tr("Windows settings"),
        Kind::ControlPanel => tr("Control Panel"),
    };
    painter.text(Pos2::new(inner.right() - 14.0, inner.center().y), Align2::RIGHT_CENTER, kind, FontId::proportional(12.0), p.text3);
}

/// One result: Explorer's icon, name over its folder, date and size.
#[allow(clippy::too_many_arguments)]
fn paint_row(
    ui: &egui::Ui,
    p: &Palette,
    rect: Rect,
    row: &Row,
    icon: Option<&egui::TextureHandle>,
    selected: bool,
    hovered: bool,
    tz: i32,
    now: i64,
    needles: &[String],
) {
    let painter = ui.painter_at(rect);
    let inner = rect.shrink2(Vec2::new(2.0, 2.0));
    if selected {
        painter.rect_filled(inner, 10.0, p.accent_soft);
    } else if hovered {
        painter.rect_filled(inner, 10.0, p.hover);
    }

    let (folder, name) = match row.path.rfind('\\') {
        Some(i) if i + 1 < row.path.len() => (&row.path[..i], &row.path[i + 1..]),
        _ => ("", row.path.as_str()),
    };
    // on a drive that is not connected: grey, and it says so
    let away = crate::away::is_away_path(&row.path);
    let folder = crate::away::shown_folder(folder);
    let (name_color, tint) = if away { (p.text3, Color32::from_white_alpha(110)) } else { (p.text, Color32::WHITE) };
    let tile = Rect::from_center_size(Pos2::new(inner.left() + 26.0, inner.center().y), Vec2::splat(32.0));
    match icon {
        Some(t) => {
            let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
            painter.image(t.id(), tile, uv, tint);
        }
        None => paint_tile(&painter, p, tile.shrink(1.0), row.is_dir, name),
    }

    let right_w = 210.0;
    let text_left = tile.right() + 14.0;
    let text_w = (inner.right() - right_w - text_left).max(80.0);
    let name_job = highlighted(name, needles, FontId::new(14.5, medium()), name_color, p.accent, text_w);
    let name_g = ui.fonts_mut(|f| f.layout_job(name_job));
    painter.galley(Pos2::new(text_left, inner.top() + 7.0), name_g, name_color);
    let folder_text = middle_elide(ui, &folder, FontId::proportional(12.0), text_w);
    painter.text(Pos2::new(text_left, inner.top() + 28.0), Align2::LEFT_TOP, folder_text, FontId::proportional(12.0), p.text3);

    let size = if row.is_dir { String::new() } else { shell::size(row.size) };
    painter.text(Pos2::new(inner.right() - 14.0, inner.center().y), Align2::RIGHT_CENTER, size, FontId::proportional(12.0), p.text3);
    painter.text(
        Pos2::new(inner.right() - 92.0, inner.center().y),
        Align2::RIGHT_CENTER,
        relative_time(row.modified, tz, now),
        FontId::proportional(12.0),
        p.text2,
    );
}

/// A content result: name, the snippet with the found words, the folder.
#[allow(clippy::too_many_arguments)]
fn paint_content_row(
    ui: &egui::Ui,
    p: &Palette,
    rect: Rect,
    row: &Row,
    icon: Option<&egui::TextureHandle>,
    line: &crate::snippets::Line,
    copies: &[String],
    selected: bool,
    hovered: bool,
    tz: i32,
    now: i64,
    needles: &[String],
) {
    let painter = ui.painter_at(rect);
    let inner = rect.shrink2(Vec2::new(2.0, 2.0));
    if selected {
        painter.rect_filled(inner, 10.0, p.accent_soft);
    } else if hovered {
        painter.rect_filled(inner, 10.0, p.hover);
    }
    let (folder, name) = match row.path.rfind('\\') {
        Some(i) if i + 1 < row.path.len() => (&row.path[..i], &row.path[i + 1..]),
        _ => ("", row.path.as_str()),
    };
    // on a drive that is not connected: grey, and it says so
    let away = crate::away::is_away_path(&row.path);
    let folder = crate::away::shown_folder(folder);
    let (name_color, tint) = if away { (p.text3, Color32::from_white_alpha(110)) } else { (p.text, Color32::WHITE) };
    let tile = Rect::from_center_size(Pos2::new(inner.left() + 26.0, inner.top() + 26.0), Vec2::splat(32.0));
    match icon {
        Some(t) => {
            painter.image(t.id(), tile, Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)), tint);
        }
        None => paint_tile(&painter, p, tile.shrink(1.0), row.is_dir, name),
    }
    let right_w = 210.0;
    let text_left = tile.right() + 14.0;
    let text_w = (inner.right() - right_w - text_left).max(80.0);
    let name_job = highlighted(name, needles, FontId::new(14.5, medium()), name_color, p.accent, text_w);
    let name_g = ui.fonts_mut(|f| f.layout_job(name_job));
    painter.galley(Pos2::new(text_left, inner.top() + 6.0), name_g, name_color);

    // the snippet runs under the name and the date column, to the right edge
    let snip_w = inner.right() - 14.0 - text_left;
    let snip_pos = Pos2::new(text_left, inner.top() + 27.0);
    match line {
        crate::snippets::Line::Excerpt(sn) => {
            let job = snippet_job(sn, p, snip_w);
            let g = ui.fonts_mut(|f| f.layout_job(job));
            painter.galley(snip_pos, g, p.text2);
        }
        crate::snippets::Line::NoExcerpt => {
            painter.text(
                snip_pos,
                Align2::LEFT_TOP,
                tr("The words are in this file"),
                FontId::proportional(12.5),
                p.text3,
            );
        }
        crate::snippets::Line::Loading => {
            // a quiet placeholder while the text is read
            let bar = Rect::from_min_size(snip_pos + Vec2::new(0.0, 5.0), Vec2::new((snip_w * 0.55).min(320.0), 7.0));
            painter.rect_filled(bar, 3.5, p.line);
        }
    }
    let folder_text = middle_elide(ui, &folder, FontId::proportional(12.0), text_w);
    let folder_rect =
        painter.text(Pos2::new(text_left, inner.top() + 47.0), Align2::LEFT_TOP, folder_text, FontId::proportional(12.0), p.text3);
    if !copies.is_empty() {
        // the same file elsewhere: one result, with how many more
        painter.text(
            Pos2::new(folder_rect.right() + 10.0, inner.top() + 47.0),
            Align2::LEFT_TOP,
            crate::trn!("+{n} copy|+{n} copies", copies.len()),
            FontId::new(12.0, medium()),
            p.accent,
        );
    }

    let size = if row.is_dir { String::new() } else { shell::size(row.size) };
    let y = inner.top() + 16.0;
    painter.text(Pos2::new(inner.right() - 14.0, y), Align2::RIGHT_CENTER, size, FontId::proportional(12.0), p.text3);
    painter.text(
        Pos2::new(inner.right() - 92.0, y),
        Align2::RIGHT_CENTER,
        relative_time(row.modified, tz, now),
        FontId::proportional(12.0),
        p.text2,
    );
}

/// One line of snippet text; the found words in accent colour and medium weight.
fn snippet_job(sn: &crate::snippets::Snippet, p: &Palette, width: f32) -> LayoutJob {
    let chars: Vec<(usize, char)> = sn.text.char_indices().collect();
    let mut job = LayoutJob::default();
    let mut i = 0;
    while i < chars.len() {
        let m = sn.marks[i];
        let mut j = i;
        while j < chars.len() && sn.marks[j] == m {
            j += 1;
        }
        let end = chars.get(j).map_or(sn.text.len(), |c| c.0);
        let format = if m {
            TextFormat::simple(FontId::new(12.5, semibold()), p.accent)
        } else {
            TextFormat::simple(FontId::proportional(12.5), p.text2)
        };
        job.append(&sn.text[chars[i].0..end], 0.0, format);
        i = j;
    }
    job.wrap.max_width = width;
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    job.wrap.overflow_character = Some('…');
    job
}

/// Folder glyph, or a coloured tile with the extension (PDF, DOCX, JPG…).
pub(crate) fn paint_tile(painter: &egui::Painter, p: &Palette, tile: Rect, is_dir: bool, name: &str) {
    if is_dir {
        let yellow = Color32::from_rgb(0xF2, 0xB8, 0x3E);
        painter.rect_filled(tile, 9.0, theme::with_alpha(yellow, if p.dark { 0.20 } else { 0.18 }));
        let body = Rect::from_center_size(tile.center() + Vec2::new(0.0, 1.5), Vec2::new(19.0, 13.0));
        let tab = Rect::from_min_size(body.min - Vec2::new(0.0, 3.0), Vec2::new(8.0, 5.0));
        painter.rect_filled(tab, 1.5, yellow);
        painter.rect_filled(body, 2.5, yellow);
        return;
    }
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).filter(|e| e.len() <= 5).unwrap_or_default();
    let color = type_color(&ext, p.dark);
    painter.rect_filled(tile, 9.0, theme::with_alpha(color, if p.dark { 0.24 } else { 0.14 }));
    let label: String = if ext.is_empty() { String::new() } else { ext.to_uppercase().chars().take(4).collect() };
    let size = if label.chars().count() >= 4 { 9.5 } else { 10.5 };
    painter.text(tile.center(), Align2::CENTER_CENTER, label, FontId::new(size, semibold()), color);
}

fn type_color(ext: &str, dark: bool) -> Color32 {
    let c = match ext {
        "pdf" => (0xE0, 0x3E, 0x36),
        "doc" | "docx" | "odt" | "rtf" | "txt" | "md" => (0x2F, 0x6F, 0xE4),
        "xls" | "xlsx" | "ods" | "csv" => (0x1E, 0x8E, 0x4E),
        "ppt" | "pptx" | "odp" => (0xD9, 0x6A, 0x2B),
        e if whereti_query::kinds::category(e) == Some(whereti_query::kinds::Category::Picture) => (0x16, 0x9E, 0x8F),
        e if whereti_query::kinds::category(e) == Some(whereti_query::kinds::Category::Audio) => (0x8E, 0x5B, 0xD6),
        e if whereti_query::kinds::category(e) == Some(whereti_query::kinds::Category::Video) => (0xC2, 0x3B, 0x7A),
        e if whereti_query::kinds::category(e) == Some(whereti_query::kinds::Category::Archive) => (0x9C, 0x6B, 0x3A),
        "exe" | "msi" | "bat" | "cmd" | "ps1" | "dll" | "lnk" => (0x55, 0x65, 0x7A),
        "rs" | "py" | "js" | "ts" | "tsx" | "jsx" | "go" | "java" | "c" | "cpp" | "h" | "cs" | "php" | "rb" | "html"
        | "css" | "json" | "yaml" | "yml" | "toml" | "xml" | "sql" | "sh" => (0xC9, 0x7A, 0x14),
        "eml" | "msg" => (0x2B, 0x8C, 0xC4),
        _ => (0x80, 0x80, 0x8C),
    };
    let base = Color32::from_rgb(c.0, c.1, c.2);
    if dark {
        theme::mix(base, Color32::WHITE, 0.30)
    } else {
        base
    }
}

/// Plain words of the query, folded, for highlighting (not ext:, !x, *.x…).
fn highlight_needles(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        // each word of a list (`factura|chitanta`, `content:a|content:b`)
        .flat_map(|w| w.split('|'))
        .map(|w| {
            ["content:", "contains:", "c:", "loc:", "location:", "place:"].iter().find_map(|p| w.strip_prefix(p)).unwrap_or(w)
        })
        .filter(|w| !w.contains(':') && !w.starts_with('!') && !w.contains(['*', '?', '\\', '|', '"']))
        .map(whereti_query::fold)
        .filter(|w| !w.is_empty())
        .collect()
}

/// The name with every folded occurrence of a needle in accent colour.
/// Folding can change lengths (ș → s, ß → ss), so matches are found in the
/// folded text and mapped back to the original characters.
fn highlighted(name: &str, needles: &[String], font: FontId, color: Color32, accent: Color32, width: f32) -> LayoutJob {
    let chars: Vec<(usize, char)> = name.char_indices().collect();
    let marked = match_mask(name, needles);
    let mut job = LayoutJob::default();
    let mut i = 0;
    while i < chars.len() {
        let m = marked[i];
        let mut j = i;
        while j < chars.len() && marked[j] == m {
            j += 1;
        }
        let start = chars[i].0;
        let end = chars.get(j).map_or(name.len(), |c| c.0);
        job.append(&name[start..end], 0.0, TextFormat::simple(font.clone(), if m { accent } else { color }));
        i = j;
    }
    job.wrap.max_width = width;
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    job.wrap.overflow_character = Some('…');
    job
}

/// For each character of `name`: is it part of a (folded) needle match?
pub(crate) fn match_mask(name: &str, needles: &[String]) -> Vec<bool> {
    let chars: Vec<char> = name.chars().collect();
    let mut folded = String::new();
    let mut owner: Vec<usize> = Vec::new(); // folded byte -> original char index
    for (ci, ch) in chars.iter().enumerate() {
        let mut piece = String::new();
        whereti_query::fold_into(&ch.to_string(), &mut piece);
        owner.extend(std::iter::repeat_n(ci, piece.len()));
        folded.push_str(&piece);
    }
    let mut marked = vec![false; chars.len()];
    for n in needles.iter().filter(|n| !n.is_empty()) {
        let mut from = 0;
        while let Some(pos) = folded[from..].find(n.as_str()) {
            let start = from + pos;
            for &o in &owner[start..start + n.len()] {
                marked[o] = true;
            }
            from = start + n.len();
        }
    }
    marked
}

/// `C:\Users\ana\…\proiect\docs`: keeps the drive and as many trailing
/// folders as fit.
fn middle_elide(ui: &egui::Ui, path: &str, font: FontId, width: f32) -> String {
    let fits =
        |s: &str| ui.fonts_mut(|f| f.layout_no_wrap(s.to_string(), font.clone(), Color32::WHITE).size().x) <= width;
    if fits(path) {
        return path.to_string();
    }
    let parts: Vec<&str> = path.split('\\').collect();
    if parts.len() < 3 {
        return path.to_string();
    }
    for keep in (1..parts.len() - 1).rev() {
        let candidate = format!("{}\\…\\{}", parts[0], parts[parts.len() - keep..].join("\\"));
        if fits(&candidate) {
            return candidate;
        }
    }
    format!("{}\\…\\{}", parts[0], parts[parts.len() - 1])
}

/// Today and the time zone, for parsing `dm:`/`taken:` in the app.
pub(crate) fn date_ctx() -> whereti_query::DateCtx {
    // the summer time rule, read again each time: the zone may have changed
    whereti_query::set_tz_rules(whereti_query::local_tz_rules());
    whereti_query::DateCtx { now: now_minutes().clamp(0, u32::MAX as i64) as u32, tz_offset: shell::tz_offset() }
}

pub(crate) fn now_minutes() -> i64 {
    let unix =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() / 60).unwrap_or(0);
    unix as i64 + 134_774 * 1440
}

/// "today, 14:32", "yesterday, 09:10", "Thu, 18:05", "Oct 12", "Mar 3, 2024"
/// - or the Romanian "azi, 14:32", "ieri, 09:10", "joi, 18:05", "12 oct.", "3 mar. 2024".
pub(crate) fn relative_time(minutes_utc: u32, tz: i32, now_utc: i64) -> String {
    if minutes_utc == 0 {
        return String::new();
    }
    let months = [
        tr("Jan"), tr("Feb"), tr("Mar"), tr("Apr"), tr("May"), tr("Jun"),
        tr("Jul"), tr("Aug"), tr("Sep"), tr("Oct"), tr("Nov"), tr("Dec"),
    ];
    let days = [tr("Mon"), tr("Tue"), tr("Wed"), tr("Thu"), tr("Fri"), tr("Sat"), tr("Sun")];
    let local = minutes_utc as i64 + tz as i64;
    let today = (now_utc + tz as i64).div_euclid(1440);
    let day = local.div_euclid(1440);
    let hm = format!("{:02}:{:02}", local.rem_euclid(1440) / 60, local.rem_euclid(1440) % 60);
    let (y, m, d) = whereti_query::civil_from_day(day);
    let (ty, _, _) = whereti_query::civil_from_day(today);
    match today - day {
        0 => trf!("today, {hm}", hm),
        1 => trf!("yesterday, {hm}", hm),
        // day 0 (1601-01-01) was a Monday
        2..=6 => trf!("{weekday}, {hm}", weekday = days[day.rem_euclid(7) as usize], hm),
        _ if y == ty => trf!("{month} {day}", month = months[(m - 1) as usize], day = d),
        _ => trf!("{month} {day}, {year}", month = months[(m - 1) as usize], day = d, year = y),
    }
}

/// The rename box of a file (F2).
struct Renaming {
    path: String,
    /// The name being typed.
    name: String,
    /// A folder (its whole name is selected, not the part before a dot).
    is_dir: bool,
    /// Just opened: select the name before the extension.
    fresh: bool,
    error: Option<String>,
    /// A rename on the network is on its way.
    busy: bool,
}

/// A file action done off the window's thread (a NAS asleep can take a
/// while to answer), and how it went.
enum Finished {
    Opened { path: String, generation: u64, result: Result<(), String> },
    Copied(Result<(), String>),
    /// Those of the files asked for that are gone now.
    Deleted { permanent: bool, result: Result<Vec<String>, String> },
    ServiceStarted(Result<(), String>),
    Renamed { path: String, new_path: String, result: Result<bool, String> },
}

/// Runs file actions on network files on threads of their own.
struct Background {
    tx: std::sync::mpsc::Sender<Finished>,
    rx: std::sync::mpsc::Receiver<Finished>,
    ctx: egui::Context,
}

impl Background {
    fn new(ctx: &egui::Context) -> Background {
        let (tx, rx) = std::sync::mpsc::channel();
        Background { tx, rx, ctx: ctx.clone() }
    }

    /// Runs `job` on a new thread with OLE (and so COM) set up, as
    /// Explorer's file operations and the clipboard need, and wakes the
    /// window with what it returns. False if the thread could not start.
    fn run(&self, job: impl FnOnce() -> Finished + Send + 'static) -> bool {
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        std::thread::Builder::new().name("file action".into()).spawn(move || {
            // SAFETY: once on this new thread, undone below before it ends.
            let ole = unsafe { windows::Win32::System::Ole::OleInitialize(None) }.is_ok();
            let done = job();
            if ole {
                // SAFETY: pairs the OleInitialize above, on the same thread.
                unsafe { windows::Win32::System::Ole::OleUninitialize() };
            }
            let _ = tx.send(done);
            ctx.request_repaint();
        })
        .is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_name_loses_what_windows_drops() {
        assert_eq!(windows_name("  new.txt "), "new.txt");
        assert_eq!(windows_name("new."), "new");
        assert_eq!(windows_name("new . . "), "new");
        assert_eq!(windows_name(".gitignore"), ".gitignore");
        assert_eq!(windows_name(" . . "), "");
    }

    #[test]
    fn delete_is_for_the_file_only_when_the_user_is_in_the_list() {
        // a window just opened on the recent files
        assert!(delete_is_for_list(true, false, false));
        // a box emptied by typing (Delete held down, Ctrl+A then Delete): still the box
        assert!(!delete_is_for_list(true, false, true));
        // text in the box, the list not touched
        assert!(!delete_is_for_list(false, false, false));
        // an arrow key or a click since the last letter
        assert!(delete_is_for_list(false, true, true));
        assert!(delete_is_for_list(true, true, true));
    }

    #[test]
    fn a_held_key_counts_once() {
        let key = |repeat| egui::Event::Key { key: Key::Delete, physical_key: None, pressed: true, repeat, modifiers: Modifiers::NONE };
        let mut held = egui::InputState::default();
        held.events = vec![key(true), key(true)];
        assert!(!pressed_once(&mut held, Key::Delete));
        assert!(held.events.is_empty(), "the repeats do not reach the search box");
        let mut pressed = egui::InputState::default();
        pressed.events = vec![key(false), key(true)];
        assert!(pressed_once(&mut pressed, Key::Delete));
    }

    #[test]
    fn english_is_the_default() {
        let _guard = crate::i18n::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::i18n::set(crate::i18n::Lang::En);
        assert_eq!(time_left(Duration::from_secs(61)), "~2 min left");
        assert_eq!(shell::count(2_509_598), "2,509,598");
        assert_eq!(shell::size(12_595), "12.3 KB");
        let now = (whereti_query::day_from_civil(2026, 10, 24) * 1440 + 720) as i64;
        let at = |y, m, d, h: i64| (whereti_query::day_from_civil(y, m, d) * 1440 + h * 60) as u32;
        assert_eq!(relative_time(at(2026, 10, 24, 11), 180, now), "today, 14:00");
        assert_eq!(relative_time(at(2026, 10, 22, 6), 180, now), "Thu, 09:00");
        assert_eq!(relative_time(at(2026, 3, 12, 6), 180, now), "Mar 12");
        assert_eq!(relative_time(at(2024, 9, 3, 6), 180, now), "Sep 3, 2024");
    }


    #[test]
    fn time_left_and_progress_text() {
        let _guard = crate::i18n::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::i18n::set(crate::i18n::Lang::Ro);
        assert_eq!(time_left(Duration::from_secs(3)), "~5 s rămase");
        assert_eq!(time_left(Duration::from_secs(42)), "~45 s rămase");
        assert_eq!(time_left(Duration::from_secs(61)), "~2 min rămase");
        assert_eq!(time_left(Duration::from_secs(7800)), "~2 h 10 min rămase");
        let c = whereti_ipc::ContentStatus { state: "indexing".into(), done: 120, queued: 236, ..Default::default() };
        assert_eq!(content_progress(&c, None), "120 din 356 de documente (33%)");
        assert_eq!(content_progress(&c, Some(Duration::from_secs(150))), "120 din 356 de documente (33%) · ~3 min rămase");
        // no estimate before there is enough to measure
        let mut eta = Eta::default();
        eta.sample(&c);
        assert_eq!(eta.left(&c), None);
    }

    #[test]
    fn relative_times_in_romanian() {
        let _guard = crate::i18n::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::i18n::set(crate::i18n::Lang::Ro);
        let day = whereti_query::day_from_civil;
        let now = day(2026, 10, 24) * 1440 + 15 * 60; // Saturday 15:00 UTC
        let at = |y, m, d, h: i64| (day(y, m, d) * 1440 + h * 60) as u32;
        assert_eq!(relative_time(at(2026, 10, 24, 11), 180, now), "azi, 14:00");
        assert_eq!(relative_time(at(2026, 10, 23, 6), 180, now), "ieri, 09:00");
        assert_eq!(relative_time(at(2026, 10, 22, 6), 180, now), "joi, 09:00");
        assert_eq!(relative_time(at(2026, 3, 12, 6), 180, now), "12 mar.");
        assert_eq!(relative_time(at(2024, 9, 3, 6), 180, now), "3 sept. 2024");
    }

    #[test]
    fn deleting_from_sets_of_copies() {
        // two sets of 3 and 2 copies, then a row found outside them
        let mut sets = vec![(0, 3), (3, 2)];
        assert_eq!(dupe_removal(&mut sets, 1), Some((1, 1)));
        assert_eq!(sets, [(0, 2), (2, 2)]);
        // a set left with one file goes whole, the next moves up
        assert_eq!(dupe_removal(&mut sets, 0), Some((0, 2)));
        assert_eq!(sets, [(0, 2)]);
        // a row after the sets is in none of them
        assert_eq!(dupe_removal(&mut sets, 2), None);
        assert_eq!(sets, [(0, 2)]);
    }

    #[test]
    fn what_the_service_says_is_translated() {
        let _guard = crate::i18n::TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::i18n::set(crate::i18n::Lang::Ro);
        assert_eq!(service_text("service not running"), "serviciul nu rulează");
        assert_eq!(
            service_text("Nu s-au putut salva excluderile: only an administrator of this PC can change this setting"),
            "Nu s-au putut salva excluderile: doar un administrator al acestui PC poate schimba această setare"
        );
        assert_eq!(service_text("something else"), "something else");
        assert!(service_text("dupe: compares files by name, size and content; content: and loc: are not applied to it").starts_with("dupe: compară"));
        crate::i18n::set(crate::i18n::Lang::En);
    }

    #[test]
    fn needles_skip_syntax() {
        assert_eq!(highlight_needles("Mașină ext:pdf !tmp *.doc raport"), vec!["masina", "raport"]);
        // the words of a list, written with or without spaces
        assert_eq!(highlight_needles("content:chirie|content:rata"), vec!["chirie", "rata"]);
        assert_eq!(highlight_needles("loc:roma | loc:paris"), vec!["roma", "paris"]);
        assert_eq!(highlight_needles("factura|chitanta ext:pdf|!tmp"), vec!["factura", "chitanta"]);
    }

    #[test]
    fn highlight_maps_folded_matches_back_to_diacritics() {
        let m = match_mask("Mașină de spălat.docx", &["masina".to_string(), "spal".to_string()]);
        let marked: String = "Mașină de spălat.docx".chars().zip(&m).filter(|(_, &b)| b).map(|(c, _)| c).collect();
        assert_eq!(marked, "Mașinăspăl");
    }
}
