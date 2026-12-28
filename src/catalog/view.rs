//! Read-only catalog access over any page view (ADR 0019, step 7).
//!
//! A [`ReadView`] is the catalog tree plus a `&dyn PageRead`: the writer's
//! pager for [`Database`](crate::catalog::Database), or a
//! [`DbSnapshot`] for a reader. Every read of the database (find by id,
//! scans, models, indexes, verify, and the query executor through
//! [`ReadView::read_model`]) lives here once, so the writer and the readers
//! share the code. The view borrows the page source and copies nothing; the
//! catalog is read from the pages of that source on every call, so there is
//! no cache that could show a snapshot newer state (ADR 0010, Q13).

use std::ops::Bound;

use crate::catalog::database::ModelRef;
use crate::catalog::descriptor::Descriptor;
use crate::catalog::error::CatalogError;
use crate::catalog::indexing::verify_indexes;
use crate::catalog::name::ModelName;
use crate::document::Uuid;
use crate::index::spec::IndexRef;
use crate::storage::btree::{BTree, BTreeScan, TreeStats, verify_file};
use crate::storage::engine::{Direction, EngineCursor};
use crate::storage::pager::read::PageRead;
use crate::storage::pager::snapshot::DbSnapshot;

/// Reads the descriptor of `name` from the catalog into `buf` and parses it.
pub(super) fn lookup<'b>(
    catalog: BTree,
    pager: &dyn PageRead,
    name: &ModelName<'_>,
    buf: &'b mut Vec<u8>,
) -> Result<Descriptor<'b>, CatalogError> {
    buf.clear();
    if !catalog.get(pager, name.as_bytes(), buf)? {
        return Err(CatalogError::ModelNotFound);
    }
    Descriptor::parse(buf)
}

/// The read side of a database: its catalog tree seen through one page view.
///
/// Cheap to copy (a reference and a root page id).
#[derive(Debug, Clone, Copy)]
pub struct ReadView<'p> {
    pager: &'p dyn PageRead,
    catalog: BTree,
}

/// Anything the read paths can run on: the [`Database`](crate::catalog::Database)
/// (writer view), a [`DbSnapshot`] (reader view) or a [`ReadView`].
///
/// The query functions ([`exec::find`](crate::query::exec::find),
/// [`aggregate`](crate::query::aggregate), ...) take `&impl ReadSource`.
pub trait ReadSource {
    /// The view of this source.
    ///
    /// # Errors
    ///
    /// [`CatalogError::NoCatalog`] if the source has no catalog, or a tree
    /// error if the catalog root cannot be opened.
    fn read_view(&self) -> Result<ReadView<'_>, CatalogError>;
}

impl ReadSource for ReadView<'_> {
    fn read_view(&self) -> Result<ReadView<'_>, CatalogError> {
        Ok(*self)
    }
}

impl ReadSource for DbSnapshot {
    fn read_view(&self) -> Result<ReadView<'_>, CatalogError> {
        ReadView::new(self)
    }
}

impl<'p> ReadView<'p> {
    /// Opens the catalog of the file as `pager` sees it: its `catalog_root`
    /// comes from the header of that view, so a snapshot reads the catalog
    /// of its own LSN.
    ///
    /// # Errors
    ///
    /// [`CatalogError::NoCatalog`] if the header has no `catalog_root`, or a
    /// tree error if the root is not a tree.
    pub fn new(pager: &'p dyn PageRead) -> Result<Self, CatalogError> {
        let root = pager.header().catalog_root.ok_or(CatalogError::NoCatalog)?;
        Ok(Self {
            pager,
            catalog: BTree::open(pager, root)?,
        })
    }

    /// A view over an already opened catalog tree (the writer keeps it).
    pub(super) const fn with_catalog(pager: &'p dyn PageRead, catalog: BTree) -> Self {
        Self { pager, catalog }
    }

    /// Calls `f` with each index of `model`, in creation order: name, fields
    /// and `unique` are on the [`IndexRef`]. The view borrows a buffer that
    /// is dropped when this returns.
    ///
    /// # Errors
    ///
    /// [`CatalogError::InvalidName`], [`CatalogError::ModelNotFound`],
    /// [`CatalogError::CorruptCatalog`], or whatever `f` returns.
    pub fn indexes(
        &self,
        model: &str,
        mut f: impl FnMut(IndexRef<'_>) -> Result<(), CatalogError>,
    ) -> Result<(), CatalogError> {
        let name = ModelName::parse(model)?;
        let mut buf = Vec::new();
        let descriptor = lookup(self.catalog, self.pager, &name, &mut buf)?;
        descriptor.indexes().try_for_each(&mut f)
    }

    /// Runs `f` with the page view and the tree, schema and indexes of
    /// `model` (ADR 0014, decision 10). Writes nothing. `f` can open an index
    /// cursor and look documents up, because both only borrow `&dyn PageRead`.
    ///
    /// # Errors
    ///
    /// [`CatalogError::InvalidName`], [`CatalogError::ModelNotFound`],
    /// [`CatalogError::CorruptCatalog`] or a tree error (all converted into
    /// `E`), or whatever `f` returns.
    pub(crate) fn read_model<R, E>(
        &self,
        model: &str,
        f: impl FnOnce(&dyn PageRead, ModelRef<'_>) -> Result<R, E>,
    ) -> Result<R, E>
    where
        E: From<CatalogError>,
    {
        let name = ModelName::parse(model).map_err(E::from)?;
        let pager = self.pager;
        // Allowed owned buffer: the descriptor bytes that `ModelRef` borrows.
        let mut buf = Vec::new();
        let descriptor = lookup(self.catalog, pager, &name, &mut buf).map_err(E::from)?;
        let tree = BTree::open(pager, descriptor.root)
            .map_err(CatalogError::from)
            .map_err(E::from)?;
        f(
            pager,
            ModelRef {
                tree,
                schema: descriptor.schema,
                indexes: descriptor.indexes,
            },
        )
    }

    /// Copies the document stored under `id` in `model` into `out` (cleared
    /// first) and returns whether it exists.
    ///
    /// # Errors
    ///
    /// [`CatalogError::InvalidName`], [`CatalogError::ModelNotFound`],
    /// [`CatalogError::CorruptCatalog`], or a tree error.
    pub fn find(&self, model: &str, id: Uuid, out: &mut Vec<u8>) -> Result<bool, CatalogError> {
        let name = ModelName::parse(model)?;
        let root = lookup(self.catalog, self.pager, &name, out)?.root;
        out.clear();
        Ok(BTree::open(self.pager, root)?.get(self.pager, id.as_bytes(), out)?)
    }

    /// Opens a cursor over the documents of `model` between `lower` and
    /// `upper` (keys are the 16 bytes of the `_id`), in `dir` order. Values
    /// are the document bytes ([`EngineCursor::next_entry`]).
    ///
    /// # Errors
    ///
    /// [`CatalogError::InvalidName`], [`CatalogError::ModelNotFound`],
    /// [`CatalogError::CorruptCatalog`], or a tree error.
    pub fn scan<'a>(
        &self,
        model: &str,
        lower: Bound<&'a [u8]>,
        upper: Bound<&'a [u8]>,
        dir: Direction,
    ) -> Result<BTreeScan<'a>, CatalogError>
    where
        'p: 'a,
    {
        let name = ModelName::parse(model)?;
        let mut buf = Vec::new();
        let root = lookup(self.catalog, self.pager, &name, &mut buf)?.root;
        let tree = BTree::open(self.pager, root)?;
        Ok(BTreeScan::open(self.pager, tree, lower, upper, dir)?)
    }

    /// Calls `f` with every model, in name order. The name and descriptor
    /// borrow from buffers that are reused for the next model.
    ///
    /// # Errors
    ///
    /// [`CatalogError::CorruptCatalog`] for a key that is not a model name or
    /// a bad descriptor, whatever `f` returns, or a tree error.
    pub fn models(
        &self,
        mut f: impl FnMut(ModelName<'_>, Descriptor<'_>) -> Result<(), CatalogError>,
    ) -> Result<(), CatalogError> {
        let mut cursor = BTreeScan::open(
            self.pager,
            self.catalog,
            Bound::Unbounded,
            Bound::Unbounded,
            Direction::Forward,
        )?;
        let mut value = Vec::new();
        while let Some(key) = cursor.next_entry(Some(&mut value))? {
            let name = std::str::from_utf8(key)
                .ok()
                .and_then(|text| ModelName::parse(text).ok())
                .ok_or(CatalogError::CorruptCatalog(
                    "catalog key is not a model name",
                ))?;
            f(name, Descriptor::parse(&value)?)?;
        }

        Ok(())
    }

    /// Checks the catalog tree, every model tree and every index tree, and
    /// that every page of the file is in exactly one of them or on the free
    /// list ([`verify_file`]). Then, for each model with indexes, checks that
    /// every document's key is in each index, that unique indexes have no
    /// duplicate prefix, and that each index has as many entries as the model
    /// has documents (ADR 0014, decision 12).
    ///
    /// On a snapshot it checks the file as of the snapshot LSN (ADR 0019,
    /// Q14), whatever the writer commits meanwhile.
    ///
    /// The returned [`TreeStats`] sum all trees: index leaf and internal pages
    /// are in `node_pages`, and index entries are in `entries` next to the
    /// documents and catalog entries.
    ///
    /// # Errors
    ///
    /// [`CatalogError::Engine`] for a violation, [`CatalogError::CorruptCatalog`]
    /// for an index that does not match its model, or the errors of
    /// [`ReadView::models`].
    pub fn verify(&self) -> Result<TreeStats, CatalogError> {
        let pager = self.pager;
        let mut trees = vec![self.catalog];
        self.models(|_, descriptor| {
            trees.push(BTree::open(pager, descriptor.root)?);
            for ix in descriptor.indexes() {
                trees.push(BTree::open(pager, ix.root())?);
            }
            Ok(())
        })?;
        let stats = verify_file(pager, &trees)?;

        self.models(|_, descriptor| {
            verify_indexes(pager, BTree::open(pager, descriptor.root)?, &descriptor)
        })?;
        Ok(stats)
    }
}
