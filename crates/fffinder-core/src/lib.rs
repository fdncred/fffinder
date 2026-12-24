//! Core of fffinder: search engine wrapper around `fff-search`, the app list,
//! file model, folder listing, the folders for the sidebar's tree, copying and
//! moving, sidebar places, settings, terminals, and formatting.

pub mod app_list;
pub mod archive;
pub mod config;
pub mod desktop_apps;
pub mod engine;
pub mod entry;
pub mod folder_views;
pub mod format;
pub mod grouping;
pub mod info;
pub mod kind;
pub mod listing;
pub mod media;
pub mod ops;
pub mod pdf;
pub mod places;
pub mod saved_index;
pub mod servers;
pub mod subfolders;
pub mod terminals;
pub mod thumbnailers;

pub use config::{
    Appearance, ColumnSetting, Config, ListColumn, SearchCase, SearchSettings, SidebarMode,
    SmartFolder, ViewMode,
};
pub use engine::{
    Engine, EngineOptions, FolderStats, Gone, GrepHit, GrepModeKind, GrepRequest, GrepResponse,
    IndexedItem, Leaving, RootStatus, SearchHit, SearchRequest, SearchResponse, Watch,
};
pub use entry::FileEntry;
pub use grouping::GroupKey;
pub use kind::{FileKind, KindFilter};
pub use listing::{SortKey, SortOrder};
