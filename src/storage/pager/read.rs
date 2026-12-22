//! Read-only view of a paged file (ADR 0019).

use std::fmt::Debug;

use crate::storage::pager::{
    error::PagerError,
    file_header::FileHeader,
    types::{PageId, PageSize},
};

/// A source of pages that can be read but not changed.
///
/// B+Tree, cursor, catalog and query read paths take `&dyn PageRead` instead of
/// `&Pager`, so they can run over any consistent view of the file. Writers keep
/// using `&mut Pager`. `Debug` is a supertrait so views can sit inside `Debug`
/// structs such as cursors.
pub trait PageRead: Debug {
    /// Reads page `page_id` into `buffer` and verifies its checksum.
    ///
    /// # Errors
    ///
    /// The same errors as [`Pager::read_page`](crate::storage::pager::disk::Pager::read_page).
    fn read_page(&self, page_id: PageId, buffer: &mut [u8]) -> Result<(), PagerError>;

    /// Returns the size of every page in the file.
    fn page_size(&self) -> PageSize;

    /// Returns the file header as this view sees it. `page_count` and
    /// `catalog_root` are read through it.
    fn header(&self) -> FileHeader;
}
