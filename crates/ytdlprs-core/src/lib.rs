pub mod archive;
pub mod error;
pub mod format_selector;
pub mod format_sort;
pub mod manifest;
pub mod model;
pub mod playlist;
pub mod template;

pub use archive::DownloadArchive;
pub use error::CoreError;
pub use format_selector::{FormatSelector, select_formats};
pub use format_sort::{FormatSortSpec, compare_formats, sort_formats};
pub use model::{
    Chapter, DownloadSelection, Format, MediaInfo, PlaylistEntry, PlaylistInfo, Protocol, Subtitle,
    Thumbnail,
};
pub use playlist::PlaylistItems;
pub use template::{OutputTemplate, sanitize_filename};
