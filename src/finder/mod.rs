//! The browser window: state, navigation, search, selection, and actions.
//! Rendering lives in the submodules.

mod bars;
mod batch_rename;
mod dialogs;
mod disk_access;
mod editor;
mod explore;
mod filter;
mod fit;
mod folder_tree;
mod fps;
mod go_to;
mod groups;
mod info;
mod inline_rename;
mod list;
mod make;
mod marquee;
mod menus;
mod nu_panel;
mod open_with;
mod pdf;
mod preview;
mod preview_pane;
mod quick_look;
mod sidebar;
mod tab_bar;
mod toolbar;
mod transfer;
mod trash;
mod views;
mod volumes;

use crate::actions::*;
use crate::model::{History, Location, Moves, Selection};
use crate::nushell::{self, NuRun};
use crate::theme::ui;
use fffinder_core::listing::dir_stamp;
use fffinder_core::places::{self, Place};
use fffinder_core::terminals::{self, CUSTOM, Terminal, TerminalSetting};
use fffinder_core::{
    Config, Engine, FileEntry, GrepRequest, KindFilter, ListColumn, RootStatus, SearchRequest,
    SidebarMode, SortKey, SortOrder, ViewMode, format, listing, subfolders,
};
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::slider::{SliderEvent, SliderState};
use gpui_kit::component::{ActiveTheme as _, ElementExt as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

pub use explore::QuickLookMode;
pub use folder_tree::{NodeKey, Section};
pub use fps::ShowFps;
pub use menus::reveal_label;
pub use preview::Preview;
pub use views::path_id;

/// Shared by every window.
pub struct AppState {
    pub engine: Arc<Engine>,
    pub nu: Option<PathBuf>,
    /// Use these terminals instead of detecting them (tests).
    pub terminals: Option<Vec<Terminal>>,
}

impl Global for AppState {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchScope {
    Computer,
    Folder,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PickerOptions {
    pub multiple: bool,
}

/// What a terminal opened by fffinder runs.
#[derive(Debug, Clone)]
pub(super) enum InTerminal {
    Nu,
    Command { program: PathBuf, args: Vec<String> },
}

/// One displayed item with its labels precomputed for fast rendering.
#[derive(Clone)]
pub struct Row {
    pub entry: FileEntry,
    pub name: SharedString,
    pub date: SharedString,
    pub size: SharedString,
    pub kind: SharedString,
    /// Parent folder (search results) or the matching line (content search).
    pub detail: SharedString,
    pub highlights: Vec<(usize, usize)>,
    /// How `LS_COLORS` draws the name, when that option is on.
    pub name_style: Option<crate::nu_env::NameStyle>,
    /// Git status (`modified`, `untracked`, …), or empty when clean.
    pub git: SharedString,
    /// How deep inside open folders the row is, in the list view's tree.
    pub depth: usize,
}

impl Row {
    fn new(entry: FileEntry, highlights: Vec<(usize, usize)>, detail: Option<String>) -> Row {
        let detail = detail.unwrap_or_else(|| entry.parent().map(tildify).unwrap_or_default());
        Row {
            name: entry.name.clone().into(),
            date: entry
                .modified
                .map(format::human_date)
                .unwrap_or_default()
                .into(),
            size: entry
                .size
                .map(format::human_size)
                .unwrap_or_else(|| "--".into())
                .into(),
            kind: entry.kind_label().into(),
            git: SharedString::default(),
            depth: 0,
            detail: detail.into(),
            highlights,
            name_style: None,
            entry,
        }
    }

    /// Get the text a list column shows for this item.
    ///
    /// # Arguments
    ///
    /// * `column` - The list view's column
    ///
    /// # Returns
    ///
    /// The text, made only now for the columns that aren't usually shown
    pub fn column_text(&self, column: ListColumn) -> SharedString {
        match column {
            ListColumn::Modified => self.date.clone(),
            ListColumn::Created => self.created(),
            ListColumn::LastOpened => self.opened(),
            ListColumn::Size => self.size.clone(),
            ListColumn::Kind => self.kind.clone(),
            ListColumn::Permissions => self.permissions(),
            ListColumn::Git => self.git.clone(),
        }
    }

    /// When the item was made, for the list view's column. This and the
    /// next two are only made for rows drawn with those columns showing.
    pub fn created(&self) -> SharedString {
        self.entry
            .created
            .map(format::human_date)
            .unwrap_or_default()
            .into()
    }

    /// When the item was last opened, for the list view's column.
    pub fn opened(&self) -> SharedString {
        self.entry
            .last_opened
            .map(format::human_date)
            .unwrap_or_default()
            .into()
    }

    /// `rwxr-xr-x`, for the list view's column. Windows has no permission
    /// bits, only read-only files.
    pub fn permissions(&self) -> SharedString {
        match (self.entry.mode, self.entry.is_dir, self.entry.readonly) {
            (Some(mode), _, _) => fffinder_core::info::mode_string(mode).into(),
            (None, true, _) => "--".into(),
            (None, false, true) => "read-only".into(),
            (None, false, false) => "read-write".into(),
        }
    }
}

/// `/Users/me/src` → `~/src`.
pub fn tildify(path: &Path) -> String {
    if let Some(home) = dirs::home_dir()
        && let Ok(rest) = path.strip_prefix(&home)
    {
        if rest.as_os_str().is_empty() {
            return "~".into();
        }
        return format!("~{}{}", std::path::MAIN_SEPARATOR, rest.display());
    }
    path.display().to_string()
}

/// One pane of the column browser.
pub struct ColumnPane {
    pub dir: PathBuf,
    pub entries: Vec<FileEntry>,
    pub selected: Option<usize>,
    pub scroll: UniformListScrollHandle,
    /// The pane's width in points.
    pub width: f32,
    /// The folder's change time as of reading it. The first pane mirrors
    /// the window's listing and goes without one.
    pub stamp: Option<SystemTime>,
}

/// A folder open in place in the list view.
struct OpenFolder {
    entries: Vec<FileEntry>,
    /// The folder's change time as of reading it.
    stamp: Option<SystemTime>,
}

/// What the index is doing, for the sidebar footer and the status bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexActivity {
    /// Some location is scanning; the files found so far, across all of them.
    Scanning(usize),
    /// Every location is scanned and searchable, but fff-search still reads
    /// files in some to flag binaries, which keeps the CPU busy.
    Finishing,
}

impl IndexActivity {
    /// `None` once every location is idle. A scan anywhere wins, since its
    /// results aren't complete yet.
    pub fn of(status: &[RootStatus]) -> Option<IndexActivity> {
        if status.iter().any(|s| s.scanning) {
            Some(IndexActivity::Scanning(
                status.iter().map(|s| s.indexed_files).sum(),
            ))
        } else if status.iter().any(|s| s.finishing) {
            Some(IndexActivity::Finishing)
        } else {
            None
        }
    }
}

/// Why the window can't show its location's items.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ListingError {
    message: String,
    /// Full Disk Access would let fffinder show them.
    needs_access: bool,
}

impl ListingError {
    fn new(message: String) -> ListingError {
        ListingError {
            message,
            needs_access: false,
        }
    }
}

impl From<crate::trash_bin::TrashError> for ListingError {
    fn from(err: crate::trash_bin::TrashError) -> ListingError {
        ListingError {
            needs_access: matches!(err, crate::trash_bin::TrashError::NeedsFullDiskAccess),
            message: err.to_string(),
        }
    }
}

#[derive(Default)]
pub struct SearchStats {
    pub elapsed: Duration,
    pub total_matched: usize,
    pub indexing: bool,
    /// A content search hit the time limit before searching every file.
    pub stopped: bool,
}

pub struct Finder {
    focus: FocusHandle,
    files_focus: FocusHandle,
    pub(crate) engine: Arc<Engine>,
    pub(crate) config: Config,
    history: History,

    listing: Vec<FileEntry>,
    listing_error: Option<ListingError>,
    listing_stamp: Option<SystemTime>,
    loading: bool,
    listing_task: Task<()>,

    search_input: Entity<InputState>,
    query: String,
    scope: SearchScope,
    search_contents: bool,
    results: Vec<Row>,
    search_stats: Option<SearchStats>,
    searching: bool,
    search_task: Task<()>,
    search_gen: u64,

    rows: Vec<Row>,
    /// The groups `rows` are in, when the view uses groups.
    groups: Vec<fffinder_core::grouping::GroupSpan>,
    /// Groups collapsed in this browser, by name.
    collapsed_groups: HashSet<String>,
    selection: Selection,
    result_sort: SortOrder,
    grid_cols: usize,
    list_scroll: UniformListScrollHandle,
    /// The list's columns, when they're wider than the view.
    list_sideways: ScrollHandle,
    grid_scroll: gpui_kit::component::VirtualListScrollHandle,
    /// The icon view's lines, kept between frames.
    icon_layout: Option<groups::IconLayout>,
    strip_scroll: gpui_kit::component::VirtualListScrollHandle,
    columns_scroll: ScrollHandle,
    columns: Vec<ColumnPane>,
    active_column: usize,
    content_height: Pixels,

    previews: HashMap<PathBuf, Preview>,
    preview_tasks: HashMap<PathBuf, Task<()>>,
    /// The PDF the large preview shows page by page.
    pdf: Option<pdf::PdfView>,
    quick_look_open: bool,
    /// How Quick Look shows a structured file: as text or as data.
    quick_look_mode: QuickLookMode,
    /// Explore mode's state for the file Quick Look shows.
    explore: Option<explore::Explore>,
    quick_look_focus: FocusHandle,
    /// Quick Look's own window, while it's open (outside `--term` mode).
    quick_look_window: Option<AnyWindowHandle>,
    /// Quick Look's window is on its way.
    quick_look_opening: bool,
    /// Type-to-select: the letters typed so far and when the last arrived.
    type_select: String,
    type_select_at: Option<std::time::Instant>,
    /// Where an item was last right-clicked. Context menus don't stop
    /// propagation, so the empty-space menu around the item checks this and
    /// stays closed for the same click.
    item_menu_at: Option<Point<Pixels>>,

    nu_open: bool,
    /// The open "Rename N Items" dialog's state.
    batch: Option<batch_rename::BatchRename>,
    /// The Nushell filter bar (see filter.rs).
    filter_input: Entity<InputState>,
    filter_open: bool,
    /// The filter in effect; empty for none.
    filter: String,
    filter_task: Task<()>,
    filter_debounce: Task<()>,
    /// Paths the filter kept, for the rows in `filter_source`.
    filter_keep: Option<HashSet<PathBuf>>,
    filter_source: Option<Vec<PathBuf>>,
    filter_error: Option<String>,
    filtering: bool,
    /// Rows before the filter, for the status bar.
    unfiltered_len: usize,
    /// The result cap the current search ran with.
    search_limit: usize,
    /// The user's Nushell environment, when "use Nushell's colors and
    /// editor" is on (see nu_env.rs).
    nu_env: Option<Arc<crate::nu_env::NuEnv>>,
    ls_colors: Option<Arc<lscolors::LsColors>>,
    nu_env_error: Option<String>,
    nu_env_loading: bool,
    nu_env_task: Task<()>,
    /// Commands from the user's actions.nu, for the "Nushell Actions" menus.
    user_actions: Vec<crate::user_actions::UserAction>,
    user_actions_error: Option<String>,
    /// When actions.nu was last read, to reload it after edits.
    user_actions_stamp: Option<SystemTime>,
    user_actions_task: Task<()>,
    /// Installed terminals for "Open Nushell Here"; `None` until detected.
    terminals: Option<Vec<Terminal>>,
    terminals_task: Task<()>,
    nu_input: Entity<InputState>,
    nu_result: Option<NuRun>,
    nu_running: bool,
    nu_task: Task<()>,

    favorites: Vec<Place>,
    locations: Vec<Place>,
    /// The sidebar's folder tree, when it's on (see folder_tree.rs).
    tree: folder_tree::FolderTree,
    /// The sidebar has the keyboard, with the tree on.
    tree_focus: FocusHandle,
    sidebar_scroll: gpui_kit::component::VirtualListScrollHandle,
    /// Where the sidebar's tree is scrolled sideways, when it's wider than
    /// the sidebar.
    sidebar_sideways: ScrollHandle,
    /// The sidebar's lines, kept between frames.
    sidebar_layout: Option<sidebar::SidebarLayout>,
    /// Rereads the locations; a newer reread replaces it.
    locations_task: Task<()>,
    index_status: Vec<RootStatus>,
    status_task: Task<()>,
    /// Applies a change of search roots; a newer change replaces it.
    roots_task: Task<()>,
    /// Applies Settings › Search engine; a newer change replaces it.
    search_settings_task: Task<()>,
    watch_task: Task<()>,
    /// The app's one copy of the settings.
    settings: Entity<crate::settings::Settings>,
    /// `config` as last published, to tell what this browser has changed.
    published: Config,
    /// The open Get Info panel's contents.
    info: Option<info::InfoPanel>,
    /// Folders open in the list view's tree, and what they hold.
    expanded: HashSet<PathBuf>,
    children: HashMap<PathBuf, OpenFolder>,
    /// A look for folders changed on disk is under way.
    checking_folders: bool,
    /// Folder sizes and git statuses from the index, by folder.
    folder_stats: HashMap<PathBuf, fffinder_core::FolderStats>,
    /// The folder dragged items are waiting over, and what opens it.
    spring_folder: Option<(transfer::SpringTarget, Task<()>)>,
    /// The name being edited in place.
    renaming: Option<inline_rename::InlineRename>,
    /// How wide the toolbar was last drawn, which decides what fits in it.
    toolbar_width: Pixels,
    /// What the toolbar last showed.
    toolbar_fit: toolbar::ToolbarFit,
    /// A box being dragged around items.
    marquee: Option<marquee::Marquee>,
    /// What the selected items add up to, and the selection's revision then.
    /// The status bar asks on every frame, and a `Cell` lets a method that
    /// only reads `self` keep the answer.
    selected_size_memo: Cell<Option<(u64, Option<u64>)>>,
    /// An edge being dragged: which, where the drag began, its width then.
    resizing: Option<(list::ResizeEdge, Pixels, f32)>,
    /// How wide the list's Name column was last drawn.
    name_column_shown: Pixels,
    /// Space left on the current folder's volume.
    free_space: Option<u64>,
    /// The window's tabs, when this browser is one of them.
    host: Option<WeakEntity<crate::workspace::Workspace>>,
    /// This is split view's second pane.
    split_pane: bool,
    /// What's in the Trash, while the Trash is showing.
    trashed: Vec<crate::trash_bin::Trashed>,
    /// Copies and moves under way, and the task redrawing their progress.
    transfers: Vec<transfer::Job>,
    transfers_task: Task<()>,
    /// Frames per second for the status bar, with `--fps`.
    fps: Option<fps::FpsMeter>,
    fps_task: Task<()>,

    icon_slider: Entity<SliderState>,
    dialog_sub: Option<Subscription>,
    picker: Option<PickerOptions>,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for Finder {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Finder {
    pub fn new(
        start: Location,
        query: Option<String>,
        picker: Option<PickerOptions>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let engine = cx.global::<AppState>().engine.clone();
        let settings = crate::settings::entity(cx);
        settings.update(cx, |settings, cx| settings.reread_file(cx));
        let config = settings.read(cx).config().clone();
        crate::theme::set_ui_scale(config.ui_scale(), cx);
        let search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Search")
                .clean_on_escape()
        });
        let nu_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(
                "Nushell pipeline over the selection, e.g.  where size > 1mb | sort-by modified",
            )
        });
        let filter_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("size > 10mb and modified > ((date now) - 1wk)")
                .clean_on_escape()
        });
        let icon_slider = cx.new(|_| {
            SliderState::new()
                .min(32.)
                .max(128.)
                .step(8.)
                .default_value(config.icon_size)
        });
        let subscriptions = vec![
            cx.subscribe(&icon_slider, |this, _, event: &SliderEvent, cx| {
                if let SliderEvent::Change(value) = event {
                    this.set_icon_size(value.start(), cx);
                }
            }),
            cx.subscribe_in(&search_input, window, Self::on_search_event),
            cx.subscribe_in(&filter_input, window, Self::on_filter_event),
            cx.subscribe_in(&nu_input, window, |this, _, event, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.run_nu_pipeline(window, cx);
                }
            }),
            cx.observe_in(&settings, window, Self::adopt_settings),
            cx.observe_window_appearance(window, |this, window, cx| {
                if this.config.appearance == fffinder_core::Appearance::System {
                    crate::theme::apply(this.config.appearance, Some(window), cx);
                    // Code previews are colored for light or dark.
                    this.previews.clear();
                }
            }),
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    this.reload_locations(cx);
                    this.check_for_changes(cx);
                    this.check_rename_field(window, cx);
                }
            }),
            // Every browser dims what's cut, wherever the cut was made or ended.
            cx.observe_global::<crate::system::FileClipboard>(|_, cx| cx.notify()),
        ];
        let favorites = config
            .favorites
            .iter()
            .map(|p| places::favorite_for(p))
            .collect();
        let mut this = Finder {
            focus: cx.focus_handle(),
            files_focus: cx.focus_handle(),
            engine,
            history: History::new(start),
            listing: Vec::new(),
            listing_error: None,
            listing_stamp: None,
            loading: false,
            listing_task: Task::ready(()),
            search_input,
            query: String::new(),
            scope: SearchScope::Computer,
            search_contents: false,
            results: Vec::new(),
            search_stats: None,
            searching: false,
            search_task: Task::ready(()),
            search_gen: 0,
            rows: Vec::new(),
            groups: Vec::new(),
            collapsed_groups: HashSet::new(),
            selection: Selection::default(),
            result_sort: SortOrder {
                key: SortKey::Relevance,
                ascending: true,
            },
            grid_cols: 1,
            list_scroll: UniformListScrollHandle::new(),
            list_sideways: ScrollHandle::new(),
            grid_scroll: gpui_kit::component::VirtualListScrollHandle::new(),
            icon_layout: None,
            strip_scroll: gpui_kit::component::VirtualListScrollHandle::new(),
            columns_scroll: ScrollHandle::new(),
            columns: Vec::new(),
            active_column: 0,
            content_height: ui(400.),
            previews: HashMap::new(),
            preview_tasks: HashMap::new(),
            pdf: None,
            quick_look_open: false,
            quick_look_mode: QuickLookMode::default(),
            explore: None,
            quick_look_focus: cx.focus_handle(),
            quick_look_window: None,
            quick_look_opening: false,
            item_menu_at: None,
            type_select: String::new(),
            type_select_at: None,
            nu_open: false,
            batch: None,
            filter_input,
            filter_open: false,
            filter: String::new(),
            filter_task: Task::ready(()),
            filter_debounce: Task::ready(()),
            filter_keep: None,
            filter_source: None,
            filter_error: None,
            filtering: false,
            unfiltered_len: 0,
            search_limit: 0,
            terminals: None,
            terminals_task: Task::ready(()),
            nu_env: None,
            ls_colors: None,
            nu_env_error: None,
            nu_env_loading: false,
            nu_env_task: Task::ready(()),
            user_actions: Vec::new(),
            user_actions_error: None,
            user_actions_stamp: None,
            user_actions_task: Task::ready(()),
            nu_input,
            nu_result: None,
            nu_running: false,
            nu_task: Task::ready(()),
            favorites,
            // Read in the background below: naming a volume can wait on a
            // slow drive.
            locations: Vec::new(),
            tree: folder_tree::FolderTree::default(),
            tree_focus: cx.focus_handle(),
            sidebar_scroll: gpui_kit::component::VirtualListScrollHandle::new(),
            sidebar_sideways: ScrollHandle::new(),
            sidebar_layout: None,
            locations_task: Task::ready(()),
            index_status: Vec::new(),
            status_task: Task::ready(()),
            roots_task: Task::ready(()),
            search_settings_task: Task::ready(()),
            watch_task: Task::ready(()),
            settings,
            published: config.clone(),
            info: None,
            free_space: None,
            host: None,
            split_pane: false,
            expanded: HashSet::new(),
            children: HashMap::new(),
            checking_folders: false,
            folder_stats: HashMap::new(),
            spring_folder: None,
            renaming: None,
            // Wide until it's measured, so a first frame doesn't fold anything.
            toolbar_width: px(f32::MAX),
            toolbar_fit: toolbar::ToolbarFit::Everything,
            marquee: None,
            selected_size_memo: Cell::new(None),
            resizing: None,
            name_column_shown: Pixels::ZERO,
            trashed: Vec::new(),
            transfers: Vec::new(),
            transfers_task: Task::ready(()),
            fps: None,
            fps_task: Task::ready(()),
            icon_slider,
            dialog_sub: None,
            picker,
            _subscriptions: subscriptions,
            config,
        };
        this.show_folder_view(cx);
        this.load_listing(Vec::new(), false, cx);
        this.tree_follow_location(cx);
        this.reload_locations(cx);
        this.poll_index_status(cx);
        this.watch_folder(cx);
        this.detect_terminals(cx);
        this.load_user_actions(cx);
        if cx.has_global::<ShowFps>() {
            this.start_fps_meter(cx);
        }
        if this.config.use_nu_environment {
            this.load_nu_env(cx);
        }
        if let Some(query) = query.filter(|q| !q.trim().is_empty()) {
            this.search_input
                .update(cx, |s, cx| s.set_value(query.clone(), window, cx));
            this.set_query(query, true, cx);
        }
        this
    }

    // ----- small accessors ---------------------------------------------------

    #[doc(hidden)]
    pub fn rows_for_test(&self) -> &[Row] {
        &self.rows
    }

    #[doc(hidden)]
    pub fn tree_selection_for_test(&self) -> Option<NodeKey> {
        self.tree.selected().cloned()
    }

    #[doc(hidden)]
    pub fn tree_focused_for_test(&self, window: &Window) -> bool {
        self.tree_focus.is_focused(window)
    }

    #[doc(hidden)]
    pub fn column_names_for_test(&self) -> Vec<Vec<String>> {
        self.columns
            .iter()
            .map(|c| c.entries.iter().map(|e| e.name.clone()).collect())
            .collect()
    }

    #[doc(hidden)]
    pub fn has_preview_for_test(&self, path: &Path) -> bool {
        self.previews.contains_key(path)
    }

    /// Show these sidebar Locations instead of the machine's (tests).
    #[doc(hidden)]
    pub fn set_locations_for_test(&mut self, locations: Vec<Place>) {
        self.locations = locations;
        // A reread still running would replace them.
        self.locations_task = Task::ready(());
    }

    #[doc(hidden)]
    pub fn icon_size_for_test(&self) -> f32 {
        self.config.icon_size
    }

    pub fn search_scope(&self) -> SearchScope {
        self.scope
    }

    pub fn searches_contents(&self) -> bool {
        self.search_contents
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn nu_panel_open(&self) -> bool {
        self.nu_open
    }

    pub fn quick_look_is_open(&self) -> bool {
        self.quick_look_open
    }

    pub fn favorites(&self) -> &[Place] {
        &self.favorites
    }

    pub fn can_go_back(&self) -> bool {
        self.history.can_back()
    }

    /// The window's settings as they are now.
    pub fn config(&self) -> &Config {
        &self.config
    }

    pub fn files_focus_handle(&self) -> FocusHandle {
        self.files_focus.clone()
    }

    pub fn location(&self) -> &Location {
        self.history.current()
    }

    pub fn current_folder(&self) -> Option<&Path> {
        self.history.current().folder()
    }

    pub fn is_searching(&self) -> bool {
        !self.query.is_empty()
    }

    /// Items come from many folders (a search, Recents, sent results), so
    /// the list shows where each one is.
    pub fn shows_parent_column(&self) -> bool {
        self.is_searching() || self.current_folder().is_none()
    }

    /// Show `paths` as a results view; returns how many exist and which
    /// don't.
    pub fn show_results(
        &mut self,
        title: String,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (usize, Vec<PathBuf>) {
        let (found, missing): (Vec<PathBuf>, Vec<PathBuf>) =
            paths.into_iter().partition(|p| p.exists());
        let shown = found.len();
        if shown > 0 {
            self.navigate(
                Location::Results {
                    title,
                    paths: Arc::new(found),
                },
                window,
                cx,
            );
        }
        (shown, missing)
    }

    /// Go to `path` (a folder, or a file's folder with the file selected)
    /// and search `query`, as `fff gui` and a second launch ask.
    pub fn open_request(
        &mut self,
        path: Option<&Path>,
        query: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(path) = path {
            if path.is_dir() {
                self.navigate(Location::Folder(path.to_path_buf()), window, cx);
            } else if path.exists() {
                self.reveal_in_place(path, window, cx);
            }
        }
        if let Some(query) = query.filter(|q| !q.trim().is_empty()) {
            let query = query.to_string();
            self.search_input
                .update(cx, |s, cx| s.set_value(query.clone(), window, cx));
            self.set_query(query, true, cx);
        }
    }

    /// What `/v1/selection` reports: where the window is and its selected
    /// (or, with `all`, shown) items.
    pub fn selection_json(&self, all: bool) -> serde_json::Value {
        let location = if self.is_searching() {
            "search"
        } else {
            match self.history.current() {
                Location::Folder(_) => "folder",
                Location::Recents => "recents",
                Location::Results { .. } => "results",
                Location::Trash => "trash",
            }
        };
        let items: Vec<FileEntry> = if all {
            self.rows.iter().map(|r| r.entry.clone()).collect()
        } else {
            self.selected_entries()
        };
        serde_json::json!({
            "location": location,
            "folder": self.current_folder(),
            "query": self.is_searching().then_some(&self.query),
            "items": items.iter().map(crate::server::item_json).collect::<Vec<_>>(),
        })
    }

    /// Search results always use the list in column mode, like Finder.
    pub fn effective_view(&self) -> ViewMode {
        match self.config.view_mode {
            ViewMode::Columns if self.is_searching() || self.current_folder().is_none() => {
                ViewMode::List
            }
            mode => mode,
        }
    }

    pub fn title(&self) -> String {
        if self.is_searching() {
            format!("Searching “{}”", self.query)
        } else {
            self.history.current().title()
        }
    }

    fn sort_order(&self) -> SortOrder {
        if self.is_searching() {
            return self.result_sort;
        }
        let sort = self.config.sort;
        // Everything in a folder is in the one folder, so a sort by folder
        // chosen in Recents means nothing there.
        let spans_folders = matches!(
            self.history.current(),
            Location::Recents | Location::Results { .. }
        );
        if sort.key == SortKey::Folder && !spans_folders {
            return SortOrder {
                key: SortKey::Name,
                ..sort
            };
        }
        sort
    }

    // ----- navigation --------------------------------------------------------

    pub fn navigate(&mut self, to: Location, window: &mut Window, cx: &mut Context<Self>) {
        self.end_search(window, cx);
        if self.history.navigate(to) {
            self.location_changed(None, window, cx);
        }
    }

    fn location_changed(
        &mut self,
        select: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selection.clear();
        self.marquee = None;
        self.renaming = None;
        self.spring_folder = None;
        self.show_folder_view(cx);
        self.columns.clear();
        self.active_column = 0;
        self.expanded.clear();
        self.children.clear();
        self.folder_stats.clear();
        self.list_scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.grid_scroll.scroll_to_item(0, ScrollStrategy::Top);
        if let Some(folder) = self.current_folder() {
            self.config.last_folder = Some(folder.to_path_buf());
            self.settings_changed(cx);
        }
        window.set_window_title(&self.history.current().title());
        self.load_listing(select.into_iter().collect(), false, cx);
        self.tree_follow_location(cx);
        cx.notify();
    }

    /// Items were renamed or moved, here, by a drop, or by Undo: the
    /// history and the folder tree follow the folders among them, and the
    /// window goes where its folder went rather than show it as missing.
    ///
    /// # Arguments
    ///
    /// * `pairs` - Where each item was, and where it is now
    /// * `window` - The browser's window
    /// * `cx` - The browser's context
    ///
    /// # Returns
    ///
    /// Whether the window's folder moved, in which case it's being listed
    /// again already
    pub(super) fn follow_moves(
        &mut self,
        pairs: &[(PathBuf, PathBuf)],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if pairs.is_empty() {
            return false;
        }
        let moves = Moves::new(pairs);
        self.tree_follow_moves(pairs, &moves, cx);
        if !self.history.follow(&moves) {
            return false;
        }
        self.location_changed(None, window, cx);
        true
    }

    pub fn go_back(&mut self, _: &GoBack, window: &mut Window, cx: &mut Context<Self>) {
        let from = self.current_folder().map(Path::to_path_buf);
        self.end_search(window, cx);
        if self.history.back() {
            self.location_changed(from, window, cx);
        }
    }

    pub fn go_forward(&mut self, _: &GoForward, window: &mut Window, cx: &mut Context<Self>) {
        self.end_search(window, cx);
        if self.history.forward() {
            self.location_changed(None, window, cx);
        }
    }

    pub fn go_up(&mut self, _: &GoUp, window: &mut Window, cx: &mut Context<Self>) {
        let Some(folder) = self.current_folder().map(Path::to_path_buf) else {
            return;
        };
        if let Some(parent) = folder.parent() {
            self.end_search(window, cx);
            if self
                .history
                .navigate(Location::Folder(parent.to_path_buf()))
            {
                self.location_changed(Some(folder), window, cx);
            }
        }
    }

    fn go_home(&mut self, _: &GoHome, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(home) = dirs::home_dir() {
            self.navigate(Location::Folder(home), window, cx);
        }
    }

    fn go_recents(&mut self, _: &GoRecents, window: &mut Window, cx: &mut Context<Self>) {
        self.navigate(Location::Recents, window, cx);
    }

    fn go_trash(&mut self, _: &GoTrash, window: &mut Window, cx: &mut Context<Self>) {
        self.navigate(Location::Trash, window, cx);
    }

    /// Open a folder and select `item` in it.
    pub fn reveal_in_place(&mut self, item: &Path, window: &mut Window, cx: &mut Context<Self>) {
        let Some(parent) = item.parent() else { return };
        self.end_search(window, cx);
        self.history
            .navigate(Location::Folder(parent.to_path_buf()));
        self.location_changed(Some(item.to_path_buf()), window, cx);
    }

    // ----- listing -----------------------------------------------------------

    /// List the current location, then select the items at `select`.
    fn load_listing(&mut self, select: Vec<PathBuf>, quiet: bool, cx: &mut Context<Self>) {
        let location = self.history.current().clone();
        let show_hidden = self.config.show_hidden;
        let last_opened = self.wants_last_opened();
        let engine = self.engine.clone();
        let bin = crate::trash_bin::bin(cx);
        if !quiet {
            self.loading = true;
        }
        self.listing_task = cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    match &location {
                        Location::Folder(dir) => {
                            // Stamped before the read, so an item added while
                            // it runs moves the time past the stamp, and the
                            // next look reads the folder again.
                            let stamp = dir_stamp(dir);
                            listing::list_dir(dir, show_hidden)
                                .map(|mut entries| {
                                    if last_opened {
                                        entries.iter_mut().for_each(FileEntry::read_last_opened);
                                    }
                                    (entries, stamp, Vec::new())
                                })
                                .map_err(|err| ListingError::new(err.to_string()))
                        }
                        Location::Recents => {
                            engine.wait_ready(Duration::from_secs(60));
                            Ok((engine.recents(500), None, Vec::new()))
                        }
                        Location::Results { paths, .. } => Ok((
                            paths.iter().filter_map(FileEntry::from_path).collect(),
                            None,
                            Vec::new(),
                        )),
                        Location::Trash => bin
                            .list()
                            .map(|items| {
                                let entries = items
                                    .iter()
                                    .filter_map(|item| {
                                        let mut entry = FileEntry::from_path(&item.path)?;
                                        entry.name = item.name();
                                        Some(entry)
                                    })
                                    .collect();
                                (entries, None, items)
                            })
                            .map_err(ListingError::from),
                    }
                })
                .await;
            this.update(cx, |this, cx| {
                this.loading = false;
                match result {
                    Ok((entries, stamp, trashed)) => {
                        this.listing = entries;
                        this.listing_error = None;
                        this.listing_stamp = stamp;
                        this.trashed = trashed;
                        if let Some(dir) = this.current_folder().map(Path::to_path_buf) {
                            this.load_folder_stats(dir, cx);
                        }
                        this.tree_saw_listing(cx);
                        this.load_free_space(cx);
                    }
                    Err(err) => {
                        this.listing.clear();
                        this.listing_error = Some(err);
                        this.listing_stamp = None;
                        this.trashed.clear();
                    }
                }
                this.rebuild_rows(cx);
                this.select_paths(&select, cx);
                cx.notify();
            })
            .ok();
        });
    }

    /// Select the rows showing `paths`, with the first scrolled into view;
    /// paths not shown are passed over.
    fn select_paths(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        let found: Vec<usize> = paths
            .iter()
            .filter_map(|path| self.rows.iter().position(|r| r.entry.path == *path))
            .collect();
        if let Some((&first, rest)) = found.split_first() {
            self.selection.select_only(first);
            for &ix in rest {
                self.selection.toggle(ix);
            }
            self.scroll_to(first);
            self.selection_changed(cx);
        }
    }

    /// Reload quietly what changed on disk: the folder the window shows,
    /// folders open in place in the list, and the column view's panes.
    /// Their change times are read off the UI thread, so a stalled network
    /// volume can't freeze the window, and only a folder whose time moved is
    /// read again.
    fn check_for_changes(&mut self, cx: &mut Context<Self>) {
        self.check_tree_for_changes(cx);
        let actions = crate::user_actions::actions_path();
        if self.user_actions_stamp.is_some()
            && crate::user_actions::modified(&actions) != self.user_actions_stamp
        {
            self.load_user_actions(cx);
        }
        // A look that's slow, as on a network volume, isn't joined by more.
        if self.checking_folders {
            return;
        }
        let shown = self.folders_on_screen();
        if shown.is_empty() {
            return;
        }
        self.checking_folders = true;
        cx.spawn(async move |this, cx| {
            let changed = cx
                .background_spawn(async move { subfolders::changed(shown) })
                .await;
            this.update(cx, |this, cx| {
                this.checking_folders = false;
                this.reload_changed(changed, cx);
            })
            .ok();
        })
        .detach();
    }

    /// Each folder on screen, with its change time as of reading it.
    fn folders_on_screen(&self) -> Vec<(PathBuf, Option<SystemTime>)> {
        let mut shown = Vec::new();
        if !self.loading
            && let Some(dir) = self.current_folder()
        {
            shown.push((dir.to_path_buf(), self.listing_stamp));
        }
        if self.tree_mode() {
            shown.extend(
                self.expanded
                    .iter()
                    .filter_map(|dir| Some((dir.clone(), self.children.get(dir)?.stamp))),
            );
        }
        if self.effective_view() == ViewMode::Columns {
            shown.extend(
                self.columns
                    .iter()
                    .skip(1)
                    .map(|pane| (pane.dir.clone(), pane.stamp)),
            );
        }
        shown
    }

    /// Read each of `changed` again wherever it still shows.
    fn reload_changed(&mut self, changed: Vec<PathBuf>, cx: &mut Context<Self>) {
        for dir in changed {
            if !self.loading && self.current_folder() == Some(dir.as_path()) {
                self.load_listing(Vec::new(), true, cx);
            }
            if self.expanded.contains(&dir) && self.children.contains_key(&dir) {
                self.load_children(dir.clone(), cx);
            }
            if let Some(ix) = self.columns.iter().skip(1).position(|pane| pane.dir == dir) {
                self.load_column(ix + 1, dir, cx);
            }
        }
    }

    fn watch_folder(&mut self, cx: &mut Context<Self>) {
        self.watch_task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(2)).await;
                if this
                    .update(cx, |this, cx| this.check_for_changes(cx))
                    .is_err()
                {
                    break;
                }
            }
        });
    }

    fn refresh(&mut self, _: &Refresh, _: &mut Window, cx: &mut Context<Self>) {
        self.previews.clear();
        self.load_listing(Vec::new(), true, cx);
        if self.is_searching() {
            self.run_search(false, cx);
        }
        self.reload_columns(cx);
        self.reload_children(cx);
    }

    /// Reload the column view's panes after the first, which mirrors the rows.
    fn reload_columns(&mut self, cx: &mut Context<Self>) {
        let dirs: Vec<PathBuf> = self.columns.iter().map(|c| c.dir.clone()).collect();
        for (ix, dir) in dirs.into_iter().enumerate().skip(1) {
            self.load_column(ix, dir, cx);
        }
    }

    /// Rebuild the displayed rows from the listing or search results.
    pub fn rebuild_rows(&mut self, cx: &mut Context<Self>) {
        let old: Vec<PathBuf> = self.rows.iter().map(|r| r.entry.path.clone()).collect();
        let order = self.sort_order();
        let tree = self.tree_mode();
        let mut rows: Vec<Row> = if self.is_searching() {
            self.results.clone()
        } else if tree {
            let mut rows = Vec::with_capacity(self.listing.len());
            self.tree_rows(self.listing.clone(), 0, &mut rows);
            rows
        } else {
            // Items in the Trash show the folder they came from.
            let came_from: HashMap<&Path, String> = self
                .trashed
                .iter()
                .map(|t| (t.path.as_path(), trash::original_folder(t)))
                .collect();
            self.listing
                .iter()
                .map(|e| {
                    let detail = came_from.get(e.path.as_path()).cloned();
                    let mut entry = e.clone();
                    let git = self.decorate(&mut entry);
                    let mut row = Row::new(entry, Vec::new(), detail);
                    row.git = git.unwrap_or_default().into();
                    row
                })
                .collect()
        };
        // Recents and sent results keep their own order until a sort is chosen.
        let keep_order = matches!(
            self.history.current(),
            Location::Recents | Location::Results { .. } | Location::Trash
        ) && order == SortOrder::default();
        // The tree sorts each folder's items as it builds them.
        if order.key != SortKey::Relevance && !keep_order && !tree {
            let folders_first = self.config.folders_first;
            rows.sort_by(|a, b| {
                listing::folders_on_top(&a.entry, &b.entry, folders_first)
                    .then_with(|| listing::compare(&a.entry, &b.entry, order))
            });
        }
        self.unfiltered_len = rows.len();
        self.apply_filter_to(&mut rows, cx);
        if let Some(colors) = &self.ls_colors {
            for row in &mut rows {
                row.name_style = crate::nu_env::name_style(colors, &row.entry);
            }
        }
        let rows = self.group_rows(rows);
        let new: Vec<PathBuf> = rows.iter().map(|r| r.entry.path.clone()).collect();
        self.selection.remap(&old, &new);
        if let Some(marquee) = self.marquee.as_mut() {
            marquee.rows_changed(&old, &new);
        }
        self.rows = rows;
        if self.effective_view() == ViewMode::Columns {
            self.sync_root_column();
        }
        self.select_first_for_gallery(cx);
        cx.notify();
    }

    /// The gallery always shows an item, like Finder: pick the first one
    /// when nothing is selected.
    fn select_first_for_gallery(&mut self, cx: &mut Context<Self>) {
        if self.effective_view() == ViewMode::Gallery
            && self.selection.is_empty()
            && !self.rows.is_empty()
        {
            self.selection.select_only(0);
            self.scroll_to(0);
            self.selection_changed(cx);
        }
    }

    // ----- search ------------------------------------------------------------

    fn on_search_event(
        &mut self,
        state: &Entity<InputState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Change => {
                let value = state.read(cx).value().to_string();
                self.set_query(value, false, cx);
            }
            InputEvent::PressEnter { .. } => {
                // Return runs the search now and moves into the results.
                self.run_search(false, cx);
                if !self.rows.is_empty() {
                    self.focus_files(window, cx);
                    if self.selection.is_empty() {
                        self.selection.select_only(0);
                        self.selection_changed(cx);
                    }
                }
            }
            InputEvent::Focus | InputEvent::Blur => {}
        }
    }

    pub fn set_query(&mut self, query: String, immediate: bool, cx: &mut Context<Self>) {
        let query = query.trim().to_string();
        if query == self.query {
            return;
        }
        let was_searching = self.is_searching();
        self.query = query;
        if self.query.is_empty() {
            self.search_gen += 1;
            self.search_task = Task::ready(());
            self.results.clear();
            self.search_stats = None;
            self.searching = false;
            self.selection.clear();
            self.rebuild_rows(cx);
            return;
        }
        if !was_searching {
            self.selection.clear();
            self.result_sort = SortOrder {
                key: SortKey::Relevance,
                ascending: true,
            };
        }
        self.run_search(!immediate, cx);
    }

    fn end_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_searching() {
            self.search_input
                .update(cx, |s, cx| s.set_value("", window, cx));
            self.set_query(String::new(), true, cx);
        }
    }

    /// Run the current query on the background executor; `debounce` waits
    /// 50 ms of typing inactivity first. Stale responses are ignored.
    pub fn run_search(&mut self, debounce: bool, cx: &mut Context<Self>) {
        if self.query.is_empty() {
            return;
        }
        self.search_gen += 1;
        let generation = self.search_gen;
        let engine = self.engine.clone();
        let engine_for_retry = self.engine.clone();
        let scope = match self.scope {
            SearchScope::Computer => None,
            SearchScope::Folder => self.current_folder().map(Path::to_path_buf),
        };
        let scope_for_retry = scope.clone();
        let query = self.query.clone();
        let contents = self.search_contents;
        // A filter applies after the search, so fetch more for it to work on.
        self.search_limit = if self.filter.is_empty() {
            self.config.result_limit
        } else {
            filter::FILTER_SEARCH_LIMIT.max(self.config.result_limit)
        };
        let request = SearchRequest {
            query: query.clone(),
            scope: scope.clone(),
            kind: self.config.kind_filter,
            limit: self.search_limit,
            show_hidden: self.config.show_hidden,
            files_only: false,
        };
        self.searching = true;
        cx.notify();
        self.search_task = cx.spawn(async move |this, cx| {
            if debounce {
                cx.background_executor()
                    .timer(Duration::from_millis(50))
                    .await;
            }
            let (rows, stats, pending) = cx
                .background_spawn(async move {
                    // Counted before the search, so an index that opens while
                    // it runs isn't missed.
                    let pending = engine.pending(scope.as_deref());
                    let (rows, stats) = if contents {
                        content_search(&engine, &query, scope, request.limit)
                    } else {
                        let response = engine.search(&request);
                        let rows = response
                            .hits
                            .into_iter()
                            .map(|hit| {
                                let mut row = Row::new(hit.entry, hit.highlights, None);
                                row.git = hit.git_status.unwrap_or_default().into();
                                row
                            })
                            .collect();
                        let stats = SearchStats {
                            elapsed: response.elapsed,
                            total_matched: response.total_matched,
                            indexing: response.indexing,
                            stopped: false,
                        };
                        (rows, stats)
                    };
                    (rows, stats, pending)
                })
                .await;
            let retry = this
                .update(cx, |this, cx| {
                    if this.search_gen != generation {
                        return false;
                    }
                    this.searching = false;
                    let retry = stats.indexing;
                    this.results = rows;
                    this.search_stats = Some(stats);
                    this.rebuild_rows(cx);
                    this.selection_changed(cx);
                    retry
                })
                .unwrap_or(false);
            if retry {
                // Search again as soon as there's another index to look in:
                // a saved one opened, or a location finished indexing. Asking
                // takes each index's lock, which a scan may hold, so it's
                // asked off the UI thread. A newer search drops this task.
                let executor = cx.background_executor().clone();
                cx.background_spawn(async move {
                    while engine_for_retry.pending(scope_for_retry.as_deref()) >= pending.max(1) {
                        executor.timer(Duration::from_millis(25)).await;
                    }
                })
                .await;
                this.update(cx, |this, cx| {
                    if this.search_gen == generation {
                        this.run_search(false, cx);
                    }
                })
                .ok();
            }
        });
    }

    pub fn set_scope(&mut self, scope: SearchScope, cx: &mut Context<Self>) {
        if self.scope != scope {
            self.scope = scope;
            self.run_search(false, cx);
            // The toolbar shows the scope even when nothing is searched.
            cx.notify();
        }
    }

    pub fn set_kind(&mut self, kind: KindFilter, cx: &mut Context<Self>) {
        if self.config.kind_filter != kind {
            self.config.kind_filter = kind;
            self.settings_changed(cx);
            self.run_search(false, cx);
        }
    }

    pub fn set_search_contents(&mut self, contents: bool, cx: &mut Context<Self>) {
        if self.search_contents != contents {
            self.search_contents = contents;
            self.run_search(false, cx);
        }
    }

    fn focus_search(&mut self, _: &FocusSearch, window: &mut Window, cx: &mut Context<Self>) {
        self.search_input.update(cx, |s, cx| {
            s.focus(window, cx);
            s.select_all(window, cx);
        });
    }

    // ----- index status -------------------------------------------------------

    fn poll_index_status(&mut self, cx: &mut Context<Self>) {
        self.index_status = self.engine.status();
        self.status_task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(400))
                    .await;
                let keep_going = this
                    .update(cx, |this, cx| {
                        let was_scanning = this.index_status.iter().any(|s| s.scanning);
                        this.index_status = this.engine.status();
                        let scanning = this.index_status.iter().any(|s| s.scanning);
                        if was_scanning && !scanning {
                            // The index can now find terminals outside the app folders.
                            this.detect_terminals(cx);
                            if this.is_searching() {
                                this.run_search(false, cx);
                            }
                            if matches!(this.history.current(), Location::Recents) {
                                this.load_listing(Vec::new(), true, cx);
                            }
                            this.reload_folder_stats(cx);
                        }
                        cx.notify();
                        // Keep polling while fff-search finishes, so the
                        // footer stops saying so when it's done.
                        scanning || this.index_status.iter().any(|s| s.finishing)
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        });
    }

    /// What the index is doing now, as of the last status poll.
    pub fn index_activity(&self) -> Option<IndexActivity> {
        IndexActivity::of(&self.index_status)
    }

    /// Files found so far while some location is scanning.
    pub fn indexing_progress(&self) -> Option<usize> {
        match self.index_activity()? {
            IndexActivity::Scanning(n) => Some(n),
            IndexActivity::Finishing => None,
        }
    }

    pub fn indexed_files(&self) -> usize {
        self.index_status.iter().map(|s| s.indexed_files).sum()
    }

    pub fn set_search_roots(&mut self, roots: Vec<PathBuf>, cx: &mut Context<Self>) {
        self.config.search_roots = roots;
        self.settings_changed(cx);
        // While indexing waits for Full Disk Access, the new folders wait too.
        if !crate::disk_access::index_held(cx) {
            self.index_search_roots(cx);
        }
        cx.notify();
    }

    /// Index the folders in the search settings, off the UI thread.
    pub(super) fn index_search_roots(&mut self, cx: &mut Context<Self>) {
        let engine = self.engine.clone();
        let roots = self.config.search_roots.clone();
        self.roots_task = cx.spawn(async move |this, cx| {
            cx.background_spawn(async move { engine.set_roots(&roots) })
                .await;
            this.update(cx, |this, cx| this.poll_index_status(cx)).ok();
        });
    }

    /// Find apps by name from the app folders in "This Computer" searches,
    /// or stop.
    pub fn set_search_apps(&mut self, on: bool, cx: &mut Context<Self>) {
        self.config.search_apps = on;
        self.settings_changed(cx);
        self.engine.set_app_dirs(&self.config.app_dirs());
        if self.is_searching() {
            self.run_search(false, cx);
        }
        cx.notify();
    }

    /// Change fff-search's options (Settings › Search Engine). Options that
    /// shape the index rebuild it, off the UI thread; the search reruns.
    pub fn update_search_settings(
        &mut self,
        edit: impl FnOnce(&mut fffinder_core::SearchSettings),
        cx: &mut Context<Self>,
    ) {
        edit(&mut self.config.search);
        self.settings_changed(cx);
        let engine = self.engine.clone();
        let settings = self.config.search.clone();
        self.search_settings_task = cx.spawn(async move |this, cx| {
            cx.background_spawn(async move { engine.set_search_settings(settings) })
                .await;
            this.update(cx, |this, cx| {
                this.poll_index_status(cx);
                if this.is_searching() {
                    this.run_search(false, cx);
                }
            })
            .ok();
        });
        cx.notify();
    }

    /// The most results a search shows.
    pub fn set_result_limit(&mut self, limit: usize, cx: &mut Context<Self>) {
        self.config.result_limit = limit.max(1);
        self.settings_changed(cx);
        if self.is_searching() {
            self.run_search(false, cx);
        }
        cx.notify();
    }

    pub(super) fn rescan(&mut self, _: &Rescan, window: &mut Window, cx: &mut Context<Self>) {
        let engine = self.engine.clone();
        cx.background_spawn(async move { engine.rescan() }).detach();
        window.push_notification("Rescanning the search index…", cx);
        self.poll_index_status(cx);
    }

    // ----- selection ----------------------------------------------------------

    /// Close this window; a picker window cancels the pick.
    pub(super) fn close_window(&self, window: &mut Window) {
        if self.picker.is_some() {
            crate::picker::cancel();
        }
        window.remove_window();
    }

    pub fn focus_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.files_focus.focus(window, cx);
    }

    pub fn files_focused(&self, window: &Window) -> bool {
        self.files_focus.is_focused(window)
    }

    /// Mouse selection on row `ix` with Finder modifier semantics.
    pub fn click_row(
        &mut self,
        ix: usize,
        modifiers: Modifiers,
        click_count: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // A name still being edited here was refused by this same press, which
        // was to leave the field. The selection stays with the item being named.
        if self.renaming.is_some() {
            return;
        }
        self.focus_files(window, cx);
        if click_count >= 2 {
            self.selection.select_only(ix);
            let folder = self.rows.get(ix).filter(|row| row.entry.is_navigable());
            match folder {
                // Cmd+double-click opens a folder in a tab of its own.
                Some(row) if modifiers.secondary(cx) && self.picker.is_none() => {
                    let location = Location::Folder(row.entry.path.clone());
                    self.open_in_new_tabs(vec![location], window, cx);
                }
                _ => self.open_rows(vec![ix], window, cx),
            }
            return;
        }
        if modifiers.secondary(cx) {
            self.selection.toggle(ix);
        } else if modifiers.shift {
            self.selection.extend_to(ix);
        } else {
            self.selection.select_only(ix);
        }
        self.selection_changed(cx);
        cx.notify();
    }

    /// Right-click selects the item unless it is already part of the selection.
    pub fn right_click_row(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.item_menu_at = Some(window.mouse_position());
        self.focus_files(window, cx);
        if !self.selection.contains(ix) {
            self.selection.select_only(ix);
            self.selection_changed(cx);
        }
        cx.notify();
    }

    /// True once for the right-click that opened an item's menu.
    pub fn take_item_menu_click(&mut self, position: Point<Pixels>) -> bool {
        self.item_menu_at.take() == Some(position)
    }

    /// A press in the empty part of a view: start a box, and unless Cmd or
    /// Shift is held to add to what's selected, clear the selection.
    pub(super) fn press_in_empty_space(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // As with a click on a row: this press was refused, and only said why.
        if self.renaming.is_some() {
            return;
        }
        self.focus_files(window, cx);
        self.begin_marquee(event, cx);
        if !event.modifiers.secondary(cx) && !event.modifiers.shift {
            self.clear_selection(cx);
        }
    }

    pub fn clear_selection(&mut self, cx: &mut Context<Self>) {
        self.selection.clear();
        self.selection_changed(cx);
        cx.notify();
    }

    fn selection_changed(&mut self, cx: &mut Context<Self>) {
        let wants_preview = matches!(self.effective_view(), ViewMode::Gallery | ViewMode::Columns)
            || self.quick_look_open
            || self.shows_preview_pane();
        if wants_preview && let Some(entry) = self.primary_entry() {
            self.ensure_preview(&entry, cx);
            // Quick Look's window follows clicks in the browser.
            if self.quick_look_open {
                self.ensure_pdf(&entry, cx);
                self.ensure_explore(cx);
            }
        }
    }

    /// How much the selected items add up to, as far as their sizes are known.
    /// `None` when none of them has a known size.
    pub(super) fn selected_size(&self) -> Option<u64> {
        if self.effective_view() == ViewMode::Columns {
            return self.column_selection().and_then(|entry| entry.size);
        }
        let revision = self.selection.revision();
        if let Some((worked_out_for, size)) = self.selected_size_memo.get()
            && worked_out_for == revision
        {
            return size;
        }
        let size = self
            .selection
            .indices()
            .filter_map(|ix| self.rows.get(ix)?.entry.size)
            .reduce(u64::saturating_add);
        self.selected_size_memo.set(Some((revision, size)));
        size
    }

    /// The selected folders, in display order.
    pub(super) fn selected_folders(&self) -> Vec<PathBuf> {
        self.selected_entries()
            .into_iter()
            .filter(FileEntry::is_navigable)
            .map(|entry| entry.path)
            .collect()
    }

    /// Selected entries, in display order.
    pub fn selected_entries(&self) -> Vec<FileEntry> {
        if self.effective_view() == ViewMode::Columns {
            return self.column_selection().into_iter().collect();
        }
        self.selection
            .indices()
            .filter_map(|ix| self.rows.get(ix).map(|r| r.entry.clone()))
            .collect()
    }

    /// The focused item: the cursor, or the first selected item.
    pub fn primary_entry(&self) -> Option<FileEntry> {
        if self.effective_view() == ViewMode::Columns {
            return self.column_selection();
        }
        self.selection
            .cursor()
            .filter(|ix| self.selection.contains(*ix))
            .or_else(|| self.selection.indices().next())
            .and_then(|ix| self.rows.get(ix))
            .map(|r| r.entry.clone())
    }

    fn move_selection(
        &mut self,
        dx: isize,
        dy: isize,
        extend: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let view = self.effective_view();
        if view == ViewMode::Columns {
            self.move_in_columns(dx, dy, window, cx);
            return;
        }
        if dy == 0 && !extend && self.tree_key(dx, cx) {
            return;
        }
        let delta = match view {
            // Up and Down keep the column, across group headers.
            ViewMode::Icons => match self.selection.cursor() {
                Some(ix) if dy != 0 => self
                    .icon_step(ix, dy > 0)
                    .map_or(0, |to| to as isize - ix as isize),
                _ => dx + dy * self.grid_cols.max(1) as isize,
            },
            ViewMode::Gallery => dx + dy,
            _ => dy,
        };
        if delta == 0 {
            return;
        }
        self.selection.move_by(delta, extend, self.rows.len());
        if let Some(ix) = self.selection.cursor() {
            self.scroll_to(ix);
        }
        self.selection_changed(cx);
        cx.notify();
    }

    /// Home and End: go to the first or last item, or extend the selection
    /// to it. In columns, the same within the active column.
    fn move_to_end(
        &mut self,
        last: bool,
        extend: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.effective_view() == ViewMode::Columns {
            let col = self.active_column;
            let end = self
                .columns
                .get(col)
                .and_then(|pane| pane.entries.len().checked_sub(1));
            if let Some(end) = end {
                self.select_in_column(col, if last { end } else { 0 }, window, cx);
            }
            return;
        }
        let Some(end) = self.rows.len().checked_sub(1) else {
            return;
        };
        let ix = if last { end } else { 0 };
        if extend {
            self.selection.extend_to(ix);
        } else {
            self.selection.select_only(ix);
        }
        self.scroll_to(ix);
        self.selection_changed(cx);
        cx.notify();
    }

    /// Page Up and Page Down: move the selection a screenful of items, or
    /// extend it that far. The gallery's strip has no pages to speak of.
    pub(super) fn move_by_page(
        &mut self,
        direction: isize,
        extend: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let height = f32::from(self.content_height) / crate::theme::ui_scale();
        let lines = |line: f32| ((height / line).floor() as isize).max(1);
        let delta = match self.effective_view() {
            ViewMode::Gallery => return,
            ViewMode::Columns => {
                self.move_in_columns(0, direction * lines(views::COLUMN_ROW), window, cx);
                return;
            }
            ViewMode::List => lines(views::LIST_ROW),
            ViewMode::Icons => {
                let (_, tile_height) = views::tile_size(self.config.icon_size);
                lines(tile_height) * self.grid_cols.max(1) as isize
            }
        };
        self.selection
            .move_by(direction * delta, extend, self.rows.len());
        if let Some(ix) = self.selection.cursor() {
            self.scroll_to(ix);
        }
        self.selection_changed(cx);
        cx.notify();
    }

    pub fn scroll_to(&self, ix: usize) {
        match self.effective_view() {
            ViewMode::Icons => self
                .grid_scroll
                .scroll_to_item(self.icon_line_index(ix), ScrollStrategy::Nearest),
            ViewMode::Gallery => self.strip_scroll.scroll_to_item(ix, ScrollStrategy::Center),
            _ => self
                .list_scroll
                .scroll_to_item(self.list_line_of(ix), ScrollStrategy::Nearest),
        }
    }

    /// The letters typed so far for type-to-select, with `text` added: those
    /// typed within a second of each other, in lowercase.
    fn typed_prefix(&mut self, text: &str, cx: &App) -> String {
        let now = cx.background_executor().now();
        if self
            .type_select_at
            .is_none_or(|at| now.saturating_duration_since(at) > Duration::from_secs(1))
        {
            self.type_select.clear();
        }
        self.type_select.push_str(text);
        self.type_select_at = Some(now);
        self.type_select.to_lowercase()
    }

    /// Finder's type-to-select: letters typed within a second of each other
    /// form a prefix, and the first item starting with it is selected (or
    /// the next one after it, alphabetically, when none does).
    pub fn type_to_select(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let prefix = self.typed_prefix(text, cx);
        let pick = |names: Vec<String>| -> Option<usize> {
            let lower: Vec<String> = names.iter().map(|n| n.to_lowercase()).collect();
            lower
                .iter()
                .position(|n| n.starts_with(&prefix))
                .or_else(|| {
                    lower
                        .iter()
                        .enumerate()
                        .filter(|(_, n)| n.as_str() > prefix.as_str())
                        .min_by(|a, b| a.1.cmp(b.1))
                        .map(|(ix, _)| ix)
                })
                .or_else(|| names.len().checked_sub(1))
        };
        if self.effective_view() == ViewMode::Columns {
            let col = self.active_column;
            let Some(pane) = self.columns.get(col) else {
                return;
            };
            if let Some(ix) = pick(pane.entries.iter().map(|e| e.name.clone()).collect()) {
                self.select_in_column(col, ix, window, cx);
            }
            return;
        }
        if let Some(ix) = pick(self.rows.iter().map(|r| r.entry.name.clone()).collect()) {
            self.selection.select_only(ix);
            self.scroll_to(ix);
            self.selection_changed(cx);
            cx.notify();
        }
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.selection.select_all(self.rows.len());
        cx.notify();
    }

    fn escape(&mut self, _: &Escape, window: &mut Window, cx: &mut Context<Self>) {
        if crate::system::forget_cut(cx) {
            return;
        }
        if !self.selection.is_empty() {
            self.clear_selection(cx);
        } else if self.is_searching() {
            self.end_search(window, cx);
        } else if self.picker.is_some() {
            crate::picker::cancel();
        }
    }

    // ----- opening ------------------------------------------------------------

    fn open_selected(&mut self, _: &OpenSelected, window: &mut Window, cx: &mut Context<Self>) {
        if self.picker.is_some() {
            self.choose(&Choose, window, cx);
            return;
        }
        if self.effective_view() == ViewMode::Columns {
            if let Some(entry) = self.column_selection() {
                self.open_entries(vec![entry], window, cx);
            }
            return;
        }
        let rows: Vec<usize> = self.selection.indices().collect();
        self.open_rows(rows, window, cx);
    }

    pub fn open_rows(&mut self, rows: Vec<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let entries: Vec<FileEntry> = rows
            .into_iter()
            .filter_map(|ix| self.rows.get(ix).map(|r| r.entry.clone()))
            .collect();
        if self.picker.is_some() {
            // Double-click a folder to browse it; anything else is the choice.
            if let [only] = entries.as_slice()
                && only.is_navigable()
            {
                self.navigate(Location::Folder(only.path.clone()), window, cx);
                return;
            }
            self.choose(&Choose, window, cx);
            return;
        }
        self.open_entries(entries, window, cx);
    }

    /// Folders navigate; files and apps open with the system default (or an
    /// editor, for text files no app claims).
    pub fn open_entries(
        &mut self,
        entries: Vec<FileEntry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let query = self.is_searching().then(|| self.query.clone());
        if let Some(folder) = entries.iter().find(|e| e.is_navigable()) {
            self.navigate(Location::Folder(folder.path.clone()), window, cx);
            return;
        }
        // Archives unpack beside themselves, as Finder's Archive Utility does.
        let (archives, files): (Vec<PathBuf>, Vec<PathBuf>) = entries
            .iter()
            .map(|e| e.path.clone())
            .partition(|p| make::is_archive(p));
        self.extract_archives(archives, window, cx);
        self.open_files(files, window, cx);
        let engine = self.engine.clone();
        let paths: Vec<PathBuf> = entries.into_iter().map(|e| e.path).collect();
        cx.background_spawn(async move {
            for path in paths {
                engine.track_open(&path, query.as_deref());
            }
        })
        .detach();
    }

    pub(super) fn choose(&mut self, _: &Choose, _: &mut Window, _: &mut Context<Self>) {
        let Some(picker) = self.picker else { return };
        let mut paths: Vec<PathBuf> = self
            .selected_entries()
            .into_iter()
            .map(|e| e.path)
            .collect();
        if paths.is_empty() {
            return;
        }
        if !picker.multiple {
            paths.truncate(1);
        }
        crate::picker::choose(&paths);
    }

    // ----- view state -----------------------------------------------------------

    /// Show the view and sort last chosen in the folder being opened. A folder
    /// with none keeps the view this browser is showing.
    fn show_folder_view(&mut self, cx: &App) {
        if !self.config.remember_folder_views {
            return;
        }
        let Location::Folder(dir) = self.history.current() else {
            return;
        };
        let Some((view, sort)) = self.settings.read(cx).folder_view(dir) else {
            return;
        };
        if view != ViewMode::Gallery {
            self.forget_pdf_surface(pdf::Surface::Gallery);
        }
        self.config.view_mode = view;
        self.config.sort = sort;
        // Opening a folder isn't choosing anything, so there's nothing to publish.
        self.published.view_mode = view;
        self.published.sort = sort;
    }

    /// A view or sort was chosen: this folder opens with it from now on.
    fn remember_folder_view(&mut self, cx: &mut Context<Self>) {
        if !self.config.remember_folder_views || self.split_pane || self.is_searching() {
            return;
        }
        let Location::Folder(dir) = self.history.current() else {
            return;
        };
        let (dir, view, sort) = (dir.clone(), self.config.view_mode, self.config.sort);
        self.settings.update(cx, |settings, cx| {
            settings.remember_folder_view(dir, view, sort, cx)
        });
    }

    /// Settings: remember what's chosen in each folder, or stop.
    ///
    /// # Arguments
    ///
    /// * `on` - Whether each folder opens with the view and sort chosen in it
    pub fn set_remember_folder_views(&mut self, on: bool, cx: &mut Context<Self>) {
        self.config.remember_folder_views = on;
        self.settings_changed(cx);
        cx.notify();
    }

    pub fn set_view_mode(&mut self, mode: ViewMode, cx: &mut Context<Self>) {
        if self.config.view_mode == mode {
            // It may only have been inherited from the last folder; choosing
            // it means this folder opens with it from now on.
            self.remember_folder_view(cx);
            return;
        }
        self.config.view_mode = mode;
        if mode != ViewMode::Gallery {
            self.forget_pdf_surface(pdf::Surface::Gallery);
        }
        // Only the list shows open folders' items.
        self.rebuild_rows(cx);
        if mode == ViewMode::Columns {
            self.columns.clear();
            self.sync_root_column();
        }
        if let Some(ix) = self.selection.cursor() {
            self.scroll_to(ix);
        }
        self.select_first_for_gallery(cx);
        self.selection_changed(cx);
        self.settings_changed(cx);
        self.remember_folder_view(cx);
        cx.notify();
    }

    pub fn set_sort(&mut self, key: SortKey, cx: &mut Context<Self>) {
        let current = self.sort_order();
        let order = if current.key == key {
            SortOrder {
                key,
                ascending: !current.ascending,
            }
        } else {
            SortOrder {
                key,
                ascending: !matches!(key, SortKey::Modified | SortKey::Size),
            }
        };
        if self.is_searching() {
            self.result_sort = order;
        } else {
            self.config.sort = order;
            self.settings_changed(cx);
            self.remember_folder_view(cx);
            if key == SortKey::LastOpened {
                // Last-opened dates are only read when something needs them.
                self.load_listing(Vec::new(), true, cx);
            }
        }
        self.rebuild_rows(cx);
    }

    pub fn set_ascending(&mut self, ascending: bool, cx: &mut Context<Self>) {
        if self.is_searching() {
            self.result_sort.ascending = ascending;
        } else {
            self.config.sort.ascending = ascending;
            self.settings_changed(cx);
            self.remember_folder_view(cx);
        }
        self.rebuild_rows(cx);
    }

    pub fn current_sort(&self) -> SortOrder {
        self.sort_order()
    }

    fn toggle_hidden(&mut self, _: &ToggleHidden, _: &mut Window, cx: &mut Context<Self>) {
        self.set_show_hidden(!self.config.show_hidden, cx);
    }

    pub fn set_show_hidden(&mut self, show: bool, cx: &mut Context<Self>) {
        if self.config.show_hidden == show {
            return;
        }
        self.config.show_hidden = show;
        self.settings_changed(cx);
        self.show_hidden_changed(cx);
    }

    /// Hidden files came or went: list everything again.
    fn show_hidden_changed(&mut self, cx: &mut Context<Self>) {
        self.load_listing(Vec::new(), true, cx);
        self.reload_columns(cx);
        self.reload_children(cx);
        if self.is_searching() {
            self.run_search(false, cx);
        }
        cx.notify();
    }

    pub(super) fn toggle_sidebar(
        &mut self,
        _: &ToggleSidebar,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.config.show_sidebar = !self.config.show_sidebar;
        self.settings_changed(cx);
        cx.notify();
    }

    pub fn set_icon_size(&mut self, size: f32, cx: &mut Context<Self>) {
        self.config.icon_size = size.clamp(32., 128.);
        self.settings_changed(cx);
        cx.notify();
    }

    /// Change the preview text size; `None` goes back to the default.
    pub fn set_preview_font_size(&mut self, size: Option<f32>, cx: &mut Context<Self>) {
        use fffinder_core::config::{DEFAULT_PREVIEW_FONT_SIZE, FONT_SIZE_RANGE, in_range};
        let size = size.unwrap_or(DEFAULT_PREVIEW_FONT_SIZE);
        self.config.preview_font_size = in_range(size, FONT_SIZE_RANGE, DEFAULT_PREVIEW_FONT_SIZE);
        self.settings_changed(cx);
        cx.notify();
    }

    /// Change the Nushell panel's text size; `None` goes back to the default.
    pub fn set_nu_font_size(&mut self, size: Option<f32>, cx: &mut Context<Self>) {
        use fffinder_core::config::{DEFAULT_NU_FONT_SIZE, FONT_SIZE_RANGE, in_range};
        let size = size.unwrap_or(DEFAULT_NU_FONT_SIZE);
        self.config.nu_font_size = in_range(size, FONT_SIZE_RANGE, DEFAULT_NU_FONT_SIZE);
        self.settings_changed(cx);
        cx.notify();
    }

    /// Scale all text and controls (Settings › Text size); `None` resets it.
    pub fn set_ui_scale(&mut self, scale: Option<f32>, cx: &mut Context<Self>) {
        use fffinder_core::config::{UI_SCALE_RANGE, in_range};
        // Whole tenths, so steps land on 90%, 100%, 110%, …
        let scale = (in_range(scale.unwrap_or(1.0), UI_SCALE_RANGE, 1.0) * 10.).round() / 10.;
        self.config.ui_scale = scale;
        crate::theme::set_ui_scale(scale, cx);
        self.settings_changed(cx);
        cx.notify();
    }

    /// Scale everything 10% bigger (`steps` > 0) or smaller.
    pub fn step_ui_scale(&mut self, steps: f32, cx: &mut Context<Self>) {
        let scale = self.config.ui_scale() + steps * 0.1;
        self.set_ui_scale(Some(scale), cx);
    }

    /// Make the Nushell panel's text one point bigger (`steps` > 0) or smaller.
    pub fn step_nu_font_size(&mut self, steps: f32, cx: &mut Context<Self>) {
        let size = self.config.nu_font_size() + steps;
        self.set_nu_font_size(Some(size), cx);
    }

    /// Make the preview text one point bigger (`steps` > 0) or smaller.
    pub fn step_preview_font_size(&mut self, steps: f32, cx: &mut Context<Self>) {
        let size = self.config.preview_font_size() + steps;
        self.set_preview_font_size(Some(size), cx);
    }

    fn toggle_appearance(
        &mut self,
        _: &ToggleAppearance,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use fffinder_core::Appearance;
        self.config.appearance = if cx.theme().is_dark() {
            Appearance::Light
        } else {
            Appearance::Dark
        };
        crate::theme::apply(self.config.appearance, Some(window), cx);
        self.previews.clear();
        self.settings_changed(cx);
    }

    pub fn set_appearance(
        &mut self,
        appearance: fffinder_core::Appearance,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.config.appearance = appearance;
        crate::theme::apply(appearance, Some(window), cx);
        self.previews.clear();
        self.settings_changed(cx);
        cx.notify();
    }

    /// A setting changed in this browser: publish it, for the other browsers
    /// and the settings file.
    pub fn settings_changed(&mut self, cx: &mut Context<Self>) {
        // Split view's second pane has its own view and sidebar.
        if self.split_pane {
            self.published.show_sidebar = self.config.show_sidebar;
        }
        if self.config == self.published {
            return;
        }
        let shared_only = self.split_pane;
        let (before, after) = (&self.published, &self.config);
        self.settings.update(cx, |settings, cx| {
            settings.take_changes(before, after, shared_only, cx)
        });
        self.published.clone_from(&self.config);
    }

    /// Another browser changed a shared setting: show it here too.
    fn adopt_settings(
        &mut self,
        settings: Entity<crate::settings::Settings>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let before = self.config.clone();
        let shared = settings.read(cx).config();
        self.config.copy_shared_from(shared);
        self.published.copy_shared_from(shared);
        if self.split_pane {
            self.config.show_sidebar = before.show_sidebar;
            self.published.show_sidebar = before.show_sidebar;
        }
        if self.config == before {
            return;
        }
        if self.config.favorites != before.favorites {
            self.favorites = self
                .config
                .favorites
                .iter()
                .map(|path| places::favorite_for(path))
                .collect();
        }
        if self.config.appearance != before.appearance {
            crate::theme::apply(self.config.appearance, Some(window), cx);
            self.previews.clear();
        }
        if self.config.ui_scale != before.ui_scale {
            crate::theme::set_ui_scale(self.config.ui_scale(), cx);
        }
        if self.config.use_nu_environment != before.use_nu_environment {
            self.apply_nu_environment(cx);
        }
        if self.config.sidebar_mode != before.sidebar_mode
            || self.config.expand_to_open_folder != before.expand_to_open_folder
        {
            self.sidebar_mode_changed(cx);
        }
        let shows = |config: &Config, column: ListColumn| {
            config.list_columns.iter().any(|c| c.column == column)
        };
        // Last-opened dates and git statuses are only read while they're shown.
        let new_data = [ListColumn::LastOpened, ListColumn::Git]
            .into_iter()
            .any(|column| shows(&self.config, column) && !shows(&before, column));
        if self.config.show_hidden != before.show_hidden {
            self.show_hidden_changed(cx);
        } else if new_data || self.config.folder_sizes != before.folder_sizes {
            self.load_listing(Vec::new(), true, cx);
            self.reload_children(cx);
            self.reload_folder_stats(cx);
        } else if self.config.folders_first != before.folders_first {
            self.folders_first_changed(cx);
        }
        cx.notify();
    }

    // ----- favorites ------------------------------------------------------------

    pub fn add_favorite(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if !self.config.favorites.contains(&path) {
            self.favorites.push(places::favorite_for(&path));
            self.config.favorites.push(path);
            self.settings_changed(cx);
            cx.notify();
        }
    }

    /// Put the favorite at `from` where the one at `to` is.
    pub(super) fn move_favorite(&mut self, from: &Path, to: &Path, cx: &mut Context<Self>) {
        let favorites = &mut self.config.favorites;
        let (Some(from), Some(to)) = (
            favorites.iter().position(|path| path == from),
            favorites.iter().position(|path| path == to),
        ) else {
            return;
        };
        let moved = favorites.remove(from);
        favorites.insert(to, moved);
        let moved = self.favorites.remove(from);
        self.favorites.insert(to, moved);
        self.settings_changed(cx);
        cx.notify();
    }

    pub fn remove_favorite(&mut self, path: &Path, cx: &mut Context<Self>) {
        self.config.favorites.retain(|p| p != path);
        self.favorites.retain(|p| p.path != path);
        self.settings_changed(cx);
        cx.notify();
    }

    // ----- clipboard, reveal, trash, nushell ------------------------------------

    fn copy_path(&mut self, _: &CopyPath, window: &mut Window, cx: &mut Context<Self>) {
        let paths: Vec<PathBuf> = self
            .selected_entries()
            .into_iter()
            .map(|e| e.path)
            .collect();
        self.copy_path_text(&paths, window, cx);
    }

    /// Put the paths themselves on the clipboard as text, one per line.
    ///
    /// # Arguments
    ///
    /// * `paths` - The items; none does nothing
    /// * `window` - Where to say they were copied
    /// * `cx` - The browser's context
    pub(super) fn copy_path_text(
        &mut self,
        paths: &[PathBuf],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if paths.is_empty() {
            return;
        }
        let count = paths.len();
        let text: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
        cx.write_to_clipboard(ClipboardItem::new_string(text.join("\n")));
        window.push_notification(
            if count == 1 {
                "Copied path".to_string()
            } else {
                format!("Copied {count} paths")
            },
            cx,
        );
    }

    fn copy_as_nuon(&mut self, _: &CopyAsNuon, window: &mut Window, cx: &mut Context<Self>) {
        let paths: Vec<PathBuf> = self
            .selected_entries()
            .into_iter()
            .map(|e| e.path)
            .collect();
        if paths.is_empty() {
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(nushell::to_nuon(&paths)));
        window.push_notification("Copied as a Nushell value", cx);
    }

    fn reveal(&mut self, _: &RevealInFileManager, _: &mut Window, cx: &mut Context<Self>) {
        for entry in self.selected_entries() {
            crate::system::reveal(&entry.path, cx);
        }
    }

    fn open_in_nushell(&mut self, _: &OpenInNushell, window: &mut Window, cx: &mut Context<Self>) {
        let dir = match self.primary_entry() {
            Some(e) if e.is_dir => Some(e.path),
            Some(e) => e.parent().map(Path::to_path_buf),
            None => self.current_folder().map(Path::to_path_buf),
        }
        .or_else(dirs::home_dir);
        if let Some(dir) = dir {
            self.open_terminal_at(&dir, window, cx);
        }
    }

    pub fn open_terminal_at(&mut self, dir: &Path, window: &mut Window, cx: &mut Context<Self>) {
        self.open_in_terminal(dir, InTerminal::Nu, window, cx);
    }

    /// Open the chosen terminal in `dir`, running `nu` or another program.
    pub(super) fn open_in_terminal(
        &mut self,
        dir: &Path,
        job: InTerminal,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use gpui_kit::component::notification::NotificationType;
        let nu = cx.global::<AppState>().nu.clone();
        if matches!(job, InTerminal::Nu) && nu.is_none() {
            window.push_notification(
                (
                    NotificationType::Warning,
                    "Nushell (nu) was not found. Set its path in Settings.",
                ),
                cx,
            );
            return;
        }
        let Some(found) = self.terminals.clone() else {
            // Still detecting: finish that, then open.
            let engine = self.engine.clone();
            let dir = dir.to_path_buf();
            self.terminals_task = cx.spawn_in(window, async move |this, cx| {
                let found = cx
                    .background_spawn(async move { terminals::detect(Some(&engine)) })
                    .await;
                this.update_in(cx, |this, window, cx| {
                    this.terminals = Some(found);
                    this.open_in_terminal(&dir, job, window, cx);
                })
                .ok();
            });
            return;
        };
        let setting = self.config.terminal_setting();
        let nu = nu.unwrap_or_else(|| PathBuf::from("nu"));
        let custom = setting
            .command
            .as_deref()
            .filter(|_| setting.app.as_deref() == Some(CUSTOM))
            .and_then(|command| match &job {
                InTerminal::Nu => terminals::custom_plan(command, &nu, dir),
                InTerminal::Command { program, args } => {
                    terminals::custom_plan_command(command, program, args, dir)
                }
            });
        let env_terminal = std::env::var("TERMINAL").ok();
        let (plan, warning) = match custom {
            Some(plan) => (plan, None),
            None => match terminals::resolve(&found, &setting, env_terminal.as_deref()) {
                Some((terminal, warning)) => (
                    match &job {
                        InTerminal::Nu => terminal.plan(&nu, dir),
                        InTerminal::Command { program, args } => {
                            terminal.plan_command(program, args, dir)
                        }
                    },
                    warning,
                ),
                None => {
                    window.push_notification(
                        (
                            NotificationType::Warning,
                            "No terminal was found. Choose a command in Settings.",
                        ),
                        cx,
                    );
                    return;
                }
            },
        };
        if let Some(warning) = warning {
            window.push_notification((NotificationType::Warning, warning), cx);
        }
        let launched = crate::system::launch(plan, cx);
        cx.spawn_in(window, async move |_, cx| {
            if let Err(err) = launched.await {
                cx.update(|window, cx| {
                    window.push_notification(
                        (
                            NotificationType::Error,
                            format!("Could not open a terminal: {err}"),
                        ),
                        cx,
                    )
                })
                .ok();
            }
        })
        .detach();
    }

    /// Look for installed terminals in the background.
    pub fn detect_terminals(&mut self, cx: &mut Context<Self>) {
        if let Some(fixed) = cx.global::<AppState>().terminals.clone() {
            self.terminals = Some(fixed);
            cx.notify();
            return;
        }
        let engine = self.engine.clone();
        self.terminals_task = cx.spawn(async move |this, cx| {
            let found = cx
                .background_spawn(async move { terminals::detect(Some(&engine)) })
                .await;
            this.update(cx, |this, cx| {
                this.terminals = Some(found);
                cx.notify();
            })
            .ok();
        });
    }

    pub fn terminals(&self) -> Option<&[Terminal]> {
        self.terminals.as_deref()
    }

    /// Choose the terminal by id, [`CUSTOM`], or `None` for automatic.
    pub fn set_terminal_app(&mut self, app: Option<String>, cx: &mut Context<Self>) {
        let mut setting = self.config.terminal_setting();
        setting.app = app;
        self.config.set_terminal_setting(setting);
        self.settings_changed(cx);
        cx.notify();
    }

    pub fn set_terminal_command(&mut self, command: String, cx: &mut Context<Self>) {
        let mut setting = self.config.terminal_setting();
        setting.command = (!command.trim().is_empty()).then_some(command);
        self.config.set_terminal_setting(setting);
        self.settings_changed(cx);
        cx.notify();
    }

    /// The terminal setting for this system.
    pub fn terminal_setting(&self) -> TerminalSetting {
        self.config.terminal_setting()
    }

    pub(super) fn toggle_nu_panel(
        &mut self,
        _: &ToggleNuPanel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.nu_open = !self.nu_open;
        if self.nu_open {
            self.nu_input.update(cx, |s, cx| s.focus(window, cx));
        } else {
            self.focus_files(window, cx);
        }
        cx.notify();
    }

    /// Read actions.nu (writing the starters first if it's missing).
    pub fn load_user_actions(&mut self, cx: &mut Context<Self>) {
        let Some(nu) = cx.global::<AppState>().nu.clone() else {
            return;
        };
        let path = crate::user_actions::actions_path();
        self.user_actions_task = cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    crate::user_actions::ensure_starters(&path).map_err(|e| e.to_string())?;
                    let stamp = crate::user_actions::modified(&path);
                    crate::user_actions::discover(&nu, &path).map(|found| (found, stamp))
                })
                .await;
            this.update(cx, |this, cx| {
                match result {
                    Ok((found, stamp)) => {
                        this.user_actions = found;
                        this.user_actions_error = None;
                        this.user_actions_stamp = stamp;
                    }
                    Err(err) => {
                        this.user_actions_error = Some(err);
                        this.user_actions_stamp =
                            crate::user_actions::modified(&crate::user_actions::actions_path());
                    }
                }
                cx.notify();
            })
            .ok();
        });
    }

    pub fn user_actions(&self) -> &[crate::user_actions::UserAction] {
        &self.user_actions
    }

    pub fn user_actions_error(&self) -> Option<&str> {
        self.user_actions_error.as_deref()
    }

    /// Run an action with the selection (or everything shown) as `$in`; its
    /// result shows in the Nushell panel.
    pub fn run_user_action(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(action) = self.user_actions.get(ix).cloned() else {
            return;
        };
        let text = crate::user_actions::invocation(&crate::user_actions::actions_path(), &action);
        self.open_nu_with(&text, window, cx);
    }

    /// Open actions.nu to edit it, in the user's editor when that's on.
    pub fn edit_user_actions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let path = crate::user_actions::actions_path();
        let _ = crate::user_actions::ensure_starters(&path);
        self.open_in_editor(vec![path], window, cx);
    }

    /// Open the pipeline panel with `pipeline` filled in and run it.
    pub fn open_nu_with(&mut self, pipeline: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.nu_open = true;
        let pipeline = pipeline.to_string();
        self.nu_input
            .update(cx, |s, cx| s.set_value(pipeline, window, cx));
        self.run_nu_pipeline(window, cx);
    }

    /// Empty the pipeline and drop its result (or stop waiting for one), so
    /// the panel shows its examples again.
    pub fn clear_nu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.nu_task = Task::ready(());
        self.nu_running = false;
        self.nu_result = None;
        self.nu_input.update(cx, |s, cx| {
            s.set_value("", window, cx);
            s.focus(window, cx);
        });
        cx.notify();
    }

    /// The pipeline in the Nushell panel's field.
    pub fn nu_pipeline(&self, cx: &App) -> String {
        self.nu_input.read(cx).value().to_string()
    }

    pub fn nu_busy(&self) -> bool {
        self.nu_running
    }

    pub fn set_sidebar_visible(&mut self, visible: bool, cx: &mut Context<Self>) {
        self.config.show_sidebar = visible;
        cx.notify();
    }

    pub fn run_nu_pipeline(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let pipeline = self.nu_input.read(cx).value().trim().to_string();
        if pipeline.is_empty() {
            return;
        }
        let Some(nu) = cx.global::<AppState>().nu.clone() else {
            self.nu_result = Some(NuRun {
                output: nushell::NuOutput::Empty,
                error: Some(
                    "Nushell (nu) was not found on PATH. Set its location in Settings.".into(),
                ),
                elapsed: Duration::ZERO,
            });
            cx.notify();
            return;
        };
        // The selection, or everything shown when nothing is selected.
        let mut input = self.selected_entries();
        if input.is_empty() {
            input = self.rows.iter().map(|r| r.entry.clone()).collect();
        }
        let cwd = self
            .current_folder()
            .map(Path::to_path_buf)
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| PathBuf::from("."));
        self.nu_running = true;
        cx.notify();
        self.nu_task = cx.spawn(async move |this, cx| {
            let run = cx
                .background_spawn(
                    async move { nushell::run_pipeline(&nu, &pipeline, &input, &cwd) },
                )
                .await;
            this.update(cx, |this, cx| {
                this.nu_running = false;
                this.nu_result = Some(run);
                cx.notify();
            })
            .ok();
        });
    }

    fn new_folder(&mut self, _: &NewFolder, window: &mut Window, cx: &mut Context<Self>) {
        let Some(dir) = self.current_folder().map(Path::to_path_buf) else {
            return;
        };
        if let Some(path) = self.make_untitled_folder(&dir, window, cx) {
            self.end_search(window, cx);
            self.add_and_rename(path, window, cx);
        }
    }

    /// Make "untitled folder" (or "untitled folder 2", and so on) in `dir`,
    /// for Undo to take away again.
    ///
    /// # Arguments
    ///
    /// * `dir` - The folder to make it in
    /// * `window` - Where to say why it couldn't be made
    /// * `cx` - The browser's context
    ///
    /// # Returns
    ///
    /// The new folder, or `None` when it wasn't made
    pub(super) fn make_untitled_folder(
        &mut self,
        dir: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<PathBuf> {
        if self.wait_for_undo(window, cx) {
            return None;
        }
        let mut name = "untitled folder".to_string();
        let mut n = 2;
        // `symlink_metadata`, not `exists`, so a broken link counts as taken.
        while dir.join(&name).symlink_metadata().is_ok() {
            name = format!("untitled folder {n}");
            n += 1;
        }
        let path = dir.join(&name);
        match std::fs::create_dir(&path) {
            Ok(()) => {
                crate::undo::record(
                    "New Folder",
                    crate::undo::Change::Created(vec![path.clone()]),
                    cx,
                );
                Some(path)
            }
            Err(err) => {
                window.push_notification(
                    (
                        gpui_kit::component::notification::NotificationType::Error,
                        format!("Could not create a folder: {err}"),
                    ),
                    cx,
                );
                None
            }
        }
    }

    fn rename(&mut self, _: &Rename, window: &mut Window, cx: &mut Context<Self>) {
        let selected = self.selected_entries();
        if selected.len() > 1 {
            self.open_batch_rename(selected, window, cx);
        } else if let Some(entry) = self.primary_entry() {
            self.begin_rename(entry.path, window, cx);
        }
    }

    // ----- columns ----------------------------------------------------------------

    /// Column 0 mirrors the current folder's rows.
    fn sync_root_column(&mut self) {
        let Some(dir) = self.current_folder().map(Path::to_path_buf) else {
            return;
        };
        let entries: Vec<FileEntry> = self.rows.iter().map(|r| r.entry.clone()).collect();
        match self.columns.first_mut() {
            Some(first) if first.dir == dir => {
                let selected_path = first
                    .selected
                    .and_then(|ix| first.entries.get(ix))
                    .map(|e| e.path.clone());
                first.selected =
                    selected_path.and_then(|p| entries.iter().position(|e| e.path == p));
                first.entries = entries;
            }
            _ => {
                self.columns = vec![ColumnPane {
                    dir,
                    entries,
                    selected: None,
                    scroll: UniformListScrollHandle::new(),
                    width: self.config.column_view_width(),
                    stamp: None,
                }];
                self.active_column = 0;
            }
        }
    }

    pub fn column_selection(&self) -> Option<FileEntry> {
        let col = self.columns.get(self.active_column)?;
        col.selected.and_then(|ix| col.entries.get(ix)).cloned()
    }

    /// Select `ix` in column `col`; folders open a new column to the right.
    pub fn select_in_column(
        &mut self,
        col: usize,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_files(window, cx);
        let Some(pane) = self.columns.get_mut(col) else {
            return;
        };
        let Some(entry) = pane.entries.get(ix).cloned() else {
            return;
        };
        pane.selected = Some(ix);
        pane.scroll.scroll_to_item(ix, ScrollStrategy::Nearest);
        self.active_column = col;
        self.columns.truncate(col + 1);
        if col == 0 {
            self.selection.select_only(ix);
        }
        if entry.is_navigable() {
            let width = self.config.column_view_width();
            self.columns.push(ColumnPane {
                dir: entry.path.clone(),
                entries: Vec::new(),
                selected: None,
                scroll: UniformListScrollHandle::new(),
                width,
                stamp: None,
            });
            self.load_column(col + 1, entry.path.clone(), cx);
        } else {
            self.ensure_preview(&entry, cx);
        }
        let columns = self.columns.len();
        self.columns_scroll
            .scroll_to_item(columns.saturating_sub(1));
        cx.notify();
    }

    fn load_column(&mut self, col: usize, dir: PathBuf, cx: &mut Context<Self>) {
        let show_hidden = self.config.show_hidden;
        let sort = self.config.sort;
        let folders_first = self.config.folders_first;
        cx.spawn(async move |this, cx| {
            let (entries, stamp) = cx
                .background_spawn({
                    let dir = dir.clone();
                    async move {
                        // Stamped first, as for the window's listing.
                        let stamp = dir_stamp(&dir);
                        let mut entries = listing::list_dir(&dir, show_hidden).unwrap_or_default();
                        listing::sort_entries(&mut entries, sort, folders_first);
                        (entries, stamp)
                    }
                })
                .await;
            this.update(cx, |this, cx| {
                if let Some(pane) = this.columns.get_mut(col)
                    && pane.dir == dir
                {
                    pane.entries = entries;
                    pane.stamp = stamp;
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    fn move_in_columns(
        &mut self,
        dx: isize,
        dy: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let col = self.active_column;
        let Some(pane) = self.columns.get(col) else {
            return;
        };
        if dy != 0 {
            let len = pane.entries.len();
            if len == 0 {
                return;
            }
            let next = match pane.selected {
                Some(cur) => (cur as isize + dy).clamp(0, len as isize - 1) as usize,
                None if dy < 0 => len - 1,
                None => 0,
            };
            self.select_in_column(col, next, window, cx);
        } else if dx > 0 {
            if let Some(next) = self.columns.get(col + 1)
                && !next.entries.is_empty()
            {
                self.select_in_column(col + 1, 0, window, cx);
            }
        } else if dx < 0 && col > 0 {
            self.active_column = col - 1;
            self.columns.truncate(col + 1);
            if let Some(next) = self.columns.get_mut(col) {
                next.selected = None;
            }
            cx.notify();
        }
    }
}

/// Content search: one row per matching file, showing the first matching line.
fn content_search(
    engine: &Engine,
    query: &str,
    scope: Option<PathBuf>,
    limit: usize,
) -> (Vec<Row>, SearchStats) {
    let response = engine.grep(&GrepRequest {
        patterns: vec![query.to_string()],
        scope,
        limit: limit.max(50) * 4,
        per_file: 20,
        trim: true,
        ..Default::default()
    });
    let mut seen = HashSet::new();
    let mut rows = Vec::new();
    for hit in response.hits {
        if !seen.insert(hit.path.clone()) {
            continue;
        }
        if let Some(entry) = FileEntry::from_path(&hit.path) {
            let line = format!("{}: {}", hit.line, hit.text.trim());
            rows.push(Row::new(entry, Vec::new(), Some(line)));
        }
        if rows.len() >= limit {
            break;
        }
    }
    let stats = SearchStats {
        elapsed: response.elapsed,
        total_matched: response.files_with_matches,
        indexing: response.indexing,
        stopped: response.stopped,
    };
    (rows, stats)
}

impl Render for Finder {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.rename_frame_started();
        let (background, foreground, font) = {
            let theme = cx.theme();
            (
                theme.background,
                theme.foreground,
                theme.font_family.clone(),
            )
        };
        let show_sidebar = self.config.show_sidebar;
        div()
            .id("finder")
            .key_context(FINDER)
            .track_focus(&self.focus)
            .size_full()
            .bg(background)
            .text_color(foreground)
            .text_size(ui(13.))
            .font_family(font)
            // Open, Quick Look and Select All are bound to keys only inside the
            // file views, but menus can send them from anywhere in the window.
            .on_action(cx.listener(Self::open_selected))
            .on_action(cx.listener(Self::quick_look))
            .on_action(cx.listener(Self::quick_look_explore))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::go_back))
            .on_action(cx.listener(Self::go_forward))
            .on_action(cx.listener(Self::go_up))
            .on_action(cx.listener(Self::go_home))
            .on_action(cx.listener(Self::go_recents))
            .on_action(cx.listener(Self::go_trash))
            .on_action(cx.listener(Self::get_info))
            .on_action(cx.listener(Self::toggle_folders_first))
            .on_action(cx.listener(Self::toggle_groups))
            .on_action(cx.listener(Self::connect_to_server))
            .on_action(cx.listener(Self::new_file))
            .on_action(cx.listener(Self::duplicate))
            .on_action(cx.listener(Self::make_alias))
            .on_action(cx.listener(Self::make_symlink))
            .on_action(cx.listener(Self::compress))
            .on_action(cx.listener(Self::extract))
            .on_action(cx.listener(Self::undo_file_operation))
            .on_action(cx.listener(Self::redo_file_operation))
            .on_action(cx.listener(Self::next_pdf_page))
            .on_action(cx.listener(Self::previous_pdf_page))
            .on_action(cx.listener(Self::preview_bigger))
            .on_action(cx.listener(Self::preview_smaller))
            .on_action(cx.listener(Self::preview_reset))
            .on_action(cx.listener(Self::put_back))
            .on_action(cx.listener(Self::delete_immediately))
            .on_action(cx.listener(Self::empty_trash))
            .on_action(cx.listener(Self::focus_search))
            .on_action(cx.listener(Self::refresh))
            .on_action(cx.listener(Self::toggle_hidden))
            .on_action(cx.listener(Self::toggle_sidebar))
            .on_action(cx.listener(|this, _: &SidebarAsList, _, cx| {
                this.set_sidebar_mode(SidebarMode::List, cx)
            }))
            .on_action(cx.listener(|this, _: &SidebarAsTree, _, cx| {
                this.set_sidebar_mode(SidebarMode::Tree, cx)
            }))
            .on_action(cx.listener(Self::toggle_preview_pane))
            .on_action(cx.listener(Self::toggle_appearance))
            .on_action(cx.listener(Self::copy_path))
            .on_action(cx.listener(Self::cut_files))
            .on_action(cx.listener(Self::copy_files))
            .on_action(cx.listener(Self::paste_files))
            .on_action(cx.listener(Self::move_items_here))
            .on_action(cx.listener(Self::copy_as_nuon))
            .on_action(cx.listener(Self::reveal))
            .on_action(cx.listener(Self::open_in_nushell))
            .on_action(cx.listener(Self::toggle_nu_panel))
            .on_action(cx.listener(Self::new_folder))
            .on_action(cx.listener(Self::rename))
            .on_action(cx.listener(Self::move_to_trash))
            .on_action(cx.listener(Self::rescan))
            .on_action(cx.listener(Self::choose))
            .on_action(cx.listener(Self::show_settings))
            .on_action(cx.listener(Self::go_to_folder))
            .on_action(cx.listener(Self::search_help))
            .on_action(cx.listener(Self::toggle_filter))
            .on_action(cx.listener(|this, _: &OpenInEditor, window, cx| {
                let paths = this
                    .selected_entries()
                    .into_iter()
                    .map(|e| e.path)
                    .collect();
                this.open_in_editor(paths, window, cx);
            }))
            .on_action(
                cx.listener(|this, _: &CloseWindow, window, cx| {
                    this.close_tab_or_window(window, cx)
                }),
            )
            .on_action(cx.listener(Self::new_tab))
            .on_action(cx.listener(Self::show_next_tab))
            .on_action(cx.listener(Self::show_previous_tab))
            .on_action(cx.listener(Self::move_tab_to_new_window))
            .on_action(cx.listener(Self::toggle_split_view))
            .on_action(cx.listener(Self::copy_to_other_pane))
            .on_action(cx.listener(Self::move_to_other_pane))
            .on_action(
                cx.listener(|this, _: &ViewIcons, _, cx| this.set_view_mode(ViewMode::Icons, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ViewList, _, cx| this.set_view_mode(ViewMode::List, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ViewColumns, _, cx| {
                    this.set_view_mode(ViewMode::Columns, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &ViewGallery, _, cx| {
                    this.set_view_mode(ViewMode::Gallery, cx)
                }),
            )
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Back),
                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                    this.go_back(&GoBack, window, cx)
                }),
            )
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Forward),
                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                    this.go_forward(&GoForward, window, cx)
                }),
            )
            // Watched from here so a drag goes on wherever the mouse wanders.
            .on_drag_move(
                cx.listener(|this, event: &DragMoveEvent<list::ResizeDrag>, _, cx| {
                    let edge = event.drag(cx).0;
                    this.resize_edge(edge, event.event.position.x, cx);
                }),
            )
            .relative()
            .child(
                h_flex()
                    .size_full()
                    .items_start()
                    .when(show_sidebar, |this| {
                        this.child(self.render_sidebar(window, cx))
                    })
                    .child(
                        v_flex()
                            .flex_1()
                            .h_full()
                            .min_w_0()
                            .child(self.render_toolbar(window, cx))
                            .children(self.render_tab_bar(cx))
                            .when(self.in_trash(), |this| {
                                this.child(self.render_trash_bar(cx))
                            })
                            .when(self.is_searching(), |this| {
                                this.child(self.render_scope_bar(window, cx))
                            })
                            .when(self.filter_bar_open(), |this| {
                                this.child(self.render_filter_bar(cx))
                            })
                            .child(self.render_content(window, cx))
                            .when(self.nu_open, |this| {
                                this.child(self.render_nu_panel(window, cx))
                            })
                            .when(self.transfers_running(), |this| {
                                this.child(self.render_transfers(cx))
                            })
                            .child(self.render_path_bar(window, cx))
                            .child(self.render_status_bar(window, cx)),
                    ),
            )
            .when(show_sidebar, |this| {
                this.child(self.sidebar_handle(window, cx).test_support())
            })
            .when(self.marquee.is_some(), |this| {
                this.child(self.marquee_capture(cx))
            })
            .when(self.resizing.is_some(), |this| {
                this.child(self.resize_capture(cx))
            })
    }
}

impl Finder {
    /// The file area: key context for arrows/Space/Return, plus the active view.
    fn render_content(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = self.effective_view();
        let body = if let Some(err) = self.listing_error.clone().filter(|_| !self.is_searching()) {
            let title = match self.history.current() {
                Location::Trash => "Can’t show the Trash",
                _ => "Can’t open this folder",
            };
            self.render_message(title, &err.message, cx)
                .when(err.needs_access, |this| {
                    this.child(
                        gpui_kit::component::button::Button::new("trash-disk-access")
                            .mt(ui(10.))
                            .label("Open System Settings")
                            .on_click(|_, _, cx| {
                                crate::system::open_url(crate::disk_access::SETTINGS_URL, cx)
                            }),
                    )
                })
                .into_any_element()
        } else if self.rows.is_empty() && !self.loading && !self.searching {
            let (title, detail) = if self.is_searching() {
                match self.indexing_progress() {
                    Some(n) => (
                        "Indexing…".to_string(),
                        format!(
                            "{} files indexed so far. Results appear when indexing finishes.",
                            group_digits(n)
                        ),
                    ),
                    None => (
                        "No Results".to_string(),
                        "Try a different name, kind, or search location.".to_string(),
                    ),
                }
            } else if matches!(self.history.current(), Location::Recents) {
                (
                    "No Recent Files".into(),
                    "Files you change appear here.".into(),
                )
            } else if matches!(self.history.current(), Location::Trash) {
                (
                    "The Trash Is Empty".into(),
                    "Items you move to the Trash appear here.".into(),
                )
            } else {
                ("No Items".into(), "This folder is empty.".into())
            };
            self.render_message(&title, &detail, cx).into_any_element()
        } else if view == ViewMode::Columns {
            self.render_columns(window, cx).into_any_element()
        } else if self.rows.is_empty() {
            self.render_skeleton(view, cx).into_any_element()
        } else {
            match view {
                ViewMode::Icons => self.render_icons(window, cx).into_any_element(),
                ViewMode::List => self.render_list(window, cx).into_any_element(),
                ViewMode::Gallery => self.render_gallery(window, cx).into_any_element(),
                ViewMode::Columns => unreachable!(),
            }
        };
        let entity = cx.entity();
        div()
            .id("content")
            .test_support()
            // While a name is being edited, the file views' keys are its text.
            .key_context(if self.renaming.is_some() {
                FILES_RENAMING
            } else if self.has_split_view(cx) {
                FILES
            } else {
                FILES_ONE_PANE
            })
            .track_focus(&self.files_focus)
            .flex_1()
            .min_h_0()
            .w_full()
            .relative()
            .on_action(cx.listener(Self::escape))
            .on_action(cx.listener(|this, _: &MoveUp, window, cx| {
                this.move_selection(0, -1, false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &MoveDown, window, cx| {
                this.move_selection(0, 1, false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &MoveLeft, window, cx| {
                this.move_selection(-1, 0, false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &MoveRight, window, cx| {
                this.move_selection(1, 0, false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ExtendUp, window, cx| {
                this.move_selection(0, -1, true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ExtendDown, window, cx| {
                this.move_selection(0, 1, true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ExtendLeft, window, cx| {
                this.move_selection(-1, 0, true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ExtendRight, window, cx| {
                this.move_selection(1, 0, true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &MoveHome, window, cx| {
                this.move_to_end(false, false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &MoveEnd, window, cx| {
                this.move_to_end(true, false, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ExtendHome, window, cx| {
                this.move_to_end(false, true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ExtendEnd, window, cx| {
                this.move_to_end(true, true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ExtendPageUp, window, cx| {
                this.move_by_page(-1, true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ExtendPageDown, window, cx| {
                this.move_by_page(1, true, window, cx)
            }))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let keys = &event.keystroke;
                let m = keys.modifiers;
                if m.control || m.platform || m.alt || m.function || this.renaming.is_some() {
                    return;
                }
                if let Some(text) = keys.key_char.as_deref()
                    && !text.is_empty()
                    && !text.chars().any(char::is_control)
                    && (text != " " || !this.type_select.is_empty())
                {
                    this.type_to_select(text, window, cx);
                    cx.stop_propagation();
                }
            }))
            // Files from other apps are copied into the folder; with no
            // folder showing, a dropped folder opens instead.
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                if let Some(dest) = this.drop_folder() {
                    this.drop_files(paths.paths().to_vec(), dest, false, window, cx);
                } else if let Some(path) = paths.paths().first() {
                    if path.is_dir() {
                        this.navigate(Location::Folder(path.clone()), window, cx);
                    } else {
                        this.reveal_in_place(&path.clone(), window, cx);
                    }
                }
            }))
            .on_drop(
                cx.listener(|this, files: &views::DraggedFiles, window, cx| {
                    if let Some(dest) = this.drop_folder() {
                        this.drop_files(files.0.clone(), dest, true, window, cx);
                    }
                }),
            )
            .on_prepaint(move |bounds, _, cx| {
                entity.update(cx, |this, _| this.content_height = bounds.size.height);
            })
            .map(|this| match self.render_preview_pane(cx) {
                Some(pane) => this.child(
                    h_flex()
                        .size_full()
                        .child(div().flex_1().min_w_0().h_full().child(body))
                        .child(pane),
                ),
                None => this.child(body),
            })
    }

    /// The folder that files dropped on the view go into: the one shown,
    /// when it isn't search results.
    fn drop_folder(&self) -> Option<PathBuf> {
        self.current_folder()
            .filter(|_| !self.is_searching())
            .map(Path::to_path_buf)
    }

    fn render_message(&self, title: &str, detail: &str, cx: &Context<Self>) -> Div {
        let theme = cx.theme();
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_1()
            .child(
                div()
                    .text_size(ui(17.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.muted_foreground)
                    .child(title.to_string()),
            )
            .child(
                div()
                    .max_w(ui(420.))
                    .text_center()
                    .text_size(ui(12.))
                    .text_color(theme.muted_foreground)
                    .child(detail.to_string()),
            )
    }
}

/// 1234567 → "1,234,567".
pub fn group_digits(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI's `test` attribute would replace the standard one.
    use super::{IndexActivity, ListingError};
    use crate::trash_bin::TrashError;
    use fffinder_core::RootStatus;
    use std::path::PathBuf;

    #[test]
    fn only_a_trash_kept_out_by_macos_asks_for_full_disk_access() {
        let denied = ListingError::from(TrashError::NeedsFullDiskAccess);
        assert!(denied.needs_access);
        assert_eq!(denied.message, TrashError::NeedsFullDiskAccess.to_string());
        assert!(!ListingError::from(TrashError::NoHome).needs_access);
        assert!(!ListingError::new("Permission denied".into()).needs_access);
    }

    fn root(scanning: bool, finishing: bool, files: usize) -> RootStatus {
        RootStatus {
            path: PathBuf::from("/r"),
            scanning,
            finishing,
            indexed_files: files,
            indexed_dirs: 0,
            git_repo: false,
        }
    }

    #[test]
    fn index_activity_prefers_scanning() {
        let scanning = [root(true, false, 5), root(false, true, 7)];
        assert_eq!(
            IndexActivity::of(&scanning),
            Some(IndexActivity::Scanning(12))
        );
        let finishing = [root(false, false, 5), root(false, true, 7)];
        assert_eq!(
            IndexActivity::of(&finishing),
            Some(IndexActivity::Finishing)
        );
        assert_eq!(IndexActivity::of(&[root(false, false, 5)]), None);
        assert_eq!(IndexActivity::of(&[]), None);
    }
}
