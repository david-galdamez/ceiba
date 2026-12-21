//! The database: a pager file with a catalog tree and one tree per model
//! (ADR 0010).
//!
//! The file header `catalog_root` points to the catalog tree, a B+Tree whose
//! keys are model names and whose values are descriptors
//! ([`descriptor`](crate::catalog::descriptor)). There is no catalog cache:
//! every operation reads the catalog (ADR 0010, Q13).

// shortcut: catalog bound to the B+Tree engine, generalize when a second engine exists
// shortcut: transactions live on Database (through the pager), not on the StorageEngine trait; move them there when a second engine exists

use std::ops::Bound;
use std::path::Path;

use crate::catalog::descriptor::{self, Descriptor, IndexFields, IndexInput};
use crate::catalog::error::CatalogError;
use crate::catalog::indexing::{backfill, maintain, verify_indexes};
use crate::catalog::name::ModelName;
use crate::catalog::schema::{check_schema, validate};
use crate::document::{ArrayRef, DocumentRef, ObjectRef, Uuid};
use crate::index::spec::{IndexRef, MAX_INDEXES, validate_spec};
use crate::storage::btree::{BTree, BTreeEngine, BTreeScan, TreeStats, verify_file};
use crate::storage::engine::{Direction, EngineCursor, StorageEngine};
use crate::storage::pager::disk::{Pager, PagerOptions};
use crate::storage::pager::error::PagerError;
use crate::storage::pager::read::PageRead;
use crate::storage::pager::snapshot::ReadHandle;
use crate::storage::pager::types::PageId;

/// A database file: the engine and the root of the catalog tree.
#[derive(Debug)]
pub struct Database {
    engine: BTreeEngine,
    catalog: BTree,
}

/// The tree and schema of one model, handed out by [`Database::write_model`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct ModelRef<'b> {
    /// The model's tree.
    pub(crate) tree: BTree,
    /// The validation schema, borrowed from the descriptor buffer.
    pub(crate) schema: Option<ObjectRef<'b>>,
    /// The stored index array, borrowed from the descriptor buffer. Use
    /// [`ModelRef::index_list`] to read it.
    pub(crate) indexes: Option<ArrayRef<'b>>,
}

impl<'b> ModelRef<'b> {
    /// The indexes of the model, in creation order: at most [`MAX_INDEXES`]
    /// small views. An empty `Vec` does not allocate.
    pub(crate) fn index_list(&self) -> Vec<IndexRef<'b>> {
        Descriptor {
            root: self.tree.root(),
            schema: self.schema,
            indexes: self.indexes,
        }
        .indexes()
        .collect()
    }
}

/// Checks a document before it is written under `id`: it parses, its `_id` is
/// `id`, and it matches `schema` when there is one (ADR 0011).
///
/// # Errors
///
/// [`CatalogError::Document`], [`CatalogError::IdMismatch`] or
/// [`CatalogError::Validation`].
pub(crate) fn check_document(
    schema: Option<ObjectRef<'_>>,
    id: Uuid,
    doc: &[u8],
) -> Result<(), CatalogError> {
    let parsed = DocumentRef::parse(doc)?;
    if parsed.id() != Some(id) {
        return Err(CatalogError::IdMismatch);
    }
    if let Some(schema) = schema {
        validate(schema, parsed.root())?;
    }
    Ok(())
}

/// Creates the catalog tree and records it in the file header, as one pager
/// operation. It lands at page 1 in a new file.
fn bootstrap(pager: &mut Pager) -> Result<BTree, CatalogError> {
    pager.atomic(|p| {
        let tree = BTree::create(p)?;
        p.set_catalog_root(Some(tree.root()))?;
        Ok(tree)
    })
}

/// Reads the descriptor of `name` from the catalog into `buf` and parses it.
fn lookup<'b>(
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

/// Rewrites the descriptor of `name` with `indexes`, keeping its root and
/// schema.
fn store_descriptor(
    pager: &mut Pager,
    catalog: BTree,
    name: &ModelName<'_>,
    descriptor: &Descriptor<'_>,
    indexes: &[IndexInput<'_>],
) -> Result<(), CatalogError> {
    let mut out = Vec::new();
    descriptor::encode_stored(descriptor.root, descriptor.schema, indexes, &mut out)?;
    catalog.put(pager, name.as_bytes(), &out)?;
    Ok(())
}

impl Database {
    /// Creates a new database file with an empty catalog, and syncs it.
    ///
    /// # Errors
    ///
    /// A [`CatalogError::Pager`] if the file cannot be created (it exists, or
    /// a `-wal` file is there), or an error from creating the catalog.
    pub fn create(path: &Path, options: PagerOptions) -> Result<Self, CatalogError> {
        Self::from_pager(Pager::create(path, options)?)
    }

    /// Opens the database at `path`, recovering from the WAL if needed.
    ///
    /// # Errors
    ///
    /// See [`Database::from_pager`], plus the errors of [`Pager::open`].
    pub fn open(path: &Path) -> Result<Self, CatalogError> {
        Self::from_pager(Pager::open(path)?)
    }

    /// Builds a database over `pager`. With a `catalog_root` the catalog is
    /// opened. A file that is only the header (a crash right after
    /// `Pager::create`) gets its catalog now, and is synced.
    ///
    /// # Errors
    ///
    /// [`CatalogError::NoCatalog`] if there is no `catalog_root` and the file
    /// has other pages (written before Phase 6), or a pager or tree error.
    pub fn from_pager(mut pager: Pager) -> Result<Self, CatalogError> {
        if let Some(root) = pager.catalog_root() {
            let catalog = BTree::open(&pager, root)?;
            return Ok(Self {
                engine: BTreeEngine::new(pager),
                catalog,
            });
        }
        if pager.page_count() != 1 {
            return Err(CatalogError::NoCatalog);
        }
        let catalog = bootstrap(&mut pager)?;
        pager.sync()?;

        Ok(Self {
            engine: BTreeEngine::new(pager),
            catalog,
        })
    }

    /// Opens a transaction: every write until [`Database::commit`] or
    /// [`Database::abort`] joins it, and nothing reaches the WAL before
    /// commit (ADR 0015).
    ///
    /// # Errors
    ///
    /// A [`CatalogError::Pager`] with `TransactionInProgress` if one is open,
    /// or `Poisoned`.
    pub fn begin(&mut self) -> Result<(), CatalogError> {
        Ok(self.engine.pager_mut().begin_transaction()?)
    }

    /// Commits the open transaction as one WAL record.
    ///
    /// # Errors
    ///
    /// A [`CatalogError::Pager`] with `NoTransaction`, `TransactionAborted`
    /// (a statement failed after staging a page; the transaction is closed
    /// as an abort), or a commit error.
    pub fn commit(&mut self) -> Result<(), CatalogError> {
        Ok(self.engine.pager_mut().commit_transaction()?)
    }

    /// Aborts the open transaction, doomed or not. The database is as it was
    /// at [`Database::begin`].
    ///
    /// # Errors
    ///
    /// A [`CatalogError::Pager`] with `NoTransaction` or `Poisoned`.
    pub fn abort(&mut self) -> Result<(), CatalogError> {
        Ok(self.engine.pager_mut().abort_transaction()?)
    }

    /// Returns a handle that takes snapshots of the committed database from
    /// any thread, without borrowing the database (ADR 0019). A snapshot sees
    /// the last commit as of its creation and never an open transaction's
    /// uncommitted pages.
    #[must_use]
    pub fn read_handle(&self) -> ReadHandle {
        self.engine.pager().read_handle()
    }

    /// Whether an explicit transaction is open.
    #[must_use]
    pub const fn in_transaction(&self) -> bool {
        self.engine.pager().in_transaction()
    }

    /// Runs `f` in a transaction: commits if it returns `Ok`, aborts if it
    /// returns `Err` (and returns that error, even if the abort fails).
    ///
    /// # Errors
    ///
    /// Whatever `f` returns, or the errors of [`Database::begin`] and
    /// [`Database::commit`] converted into `E`.
    pub fn transaction<T, E>(&mut self, f: impl FnOnce(&mut Self) -> Result<T, E>) -> Result<T, E>
    where
        E: From<CatalogError>,
    {
        self.begin()?;
        match f(self) {
            Ok(value) => {
                self.commit()?;
                Ok(value)
            }
            Err(e) => {
                if self.in_transaction() {
                    // The original error wins over a failed abort.
                    let _ = self.abort();
                }
                Err(e)
            }
        }
    }

    /// Creates a model: a new empty tree and its descriptor in the catalog,
    /// as one pager operation. Any error aborts it, so the file is left as it
    /// was (same page count, nothing logged). Does not sync.
    ///
    /// `schema_json` is the validation schema as JSON text. A caller that
    /// already holds the schema as a document uses
    /// [`Database::create_model_with`].
    ///
    /// Joins an open transaction ([`Database::begin`]) and commits with it;
    /// without one it is autocommit, one WAL record per call.
    ///
    /// # Errors
    ///
    /// [`CatalogError::InvalidName`], [`CatalogError::ModelExists`],
    /// [`CatalogError::Document`] for malformed schema JSON,
    /// [`CatalogError::InvalidSchema`], or a pager or tree error.
    pub fn create_model(
        &mut self,
        name: &str,
        schema_json: Option<&str>,
    ) -> Result<(), CatalogError> {
        self.create_model_encoded(name, |root, buf| {
            descriptor::encode(root, schema_json, &[], buf)
        })
    }

    /// Like [`Database::create_model`], but the schema is already a document
    /// object (the server receives it that way, ADR 0018), so it is not
    /// serialized to JSON text and parsed again. The schema is checked
    /// ([`check_schema`]) before anything is written.
    ///
    /// # Errors
    ///
    /// As [`Database::create_model`], except for the JSON errors:
    /// [`CatalogError::InvalidSchema`] if `schema` breaks ADR 0011, and
    /// [`CatalogError::Document`] if the descriptor would be too deep.
    pub fn create_model_with(
        &mut self,
        name: &str,
        schema: Option<ObjectRef<'_>>,
    ) -> Result<(), CatalogError> {
        if let Some(schema) = schema {
            check_schema(schema)?;
        }
        self.create_model_encoded(name, |root, buf| {
            descriptor::encode_stored(root, schema, &[], buf)
        })
    }

    /// The part shared by the two `create_model` entry points: `encode`
    /// writes the descriptor for the new tree's root.
    fn create_model_encoded(
        &mut self,
        name: &str,
        encode: impl FnOnce(PageId, &mut Vec<u8>) -> Result<usize, CatalogError>,
    ) -> Result<(), CatalogError> {
        let name = ModelName::parse(name)?;
        let catalog = self.catalog;
        self.engine.pager_mut().atomic(|p| {
            let mut buf = Vec::new();
            if catalog.get(p, name.as_bytes(), &mut buf)? {
                return Err(CatalogError::ModelExists);
            }
            let tree = BTree::create(p)?;
            buf.clear();
            encode(tree.root(), &mut buf)?;
            catalog.put(p, name.as_bytes(), &buf)?;
            Ok(())
        })
    }

    /// Drops a model: frees every page of its tree and of its index trees,
    /// overflow chains included ([`BTree::destroy`]), and deletes its descriptor from the catalog, as
    /// one pager operation. Any error aborts it, so the file is left as it
    /// was. Does not sync.
    ///
    /// The whole drop is one WAL record with an image of every freed page
    /// (ADR 0010, Consequences).
    ///
    ///
    /// Joins an open transaction ([`Database::begin`]) and commits with it;
    /// without one it is autocommit, one WAL record per call.
    ///
    /// # Errors
    ///
    /// [`CatalogError::InvalidName`], [`CatalogError::ModelNotFound`],
    /// [`CatalogError::CorruptCatalog`] for a bad descriptor, or a pager or
    /// tree error.
    pub fn drop_model(&mut self, name: &str) -> Result<(), CatalogError> {
        let name = ModelName::parse(name)?;
        let catalog = self.catalog;
        self.engine.pager_mut().atomic(|p| {
            let mut buf = Vec::new();
            if !catalog.get(p, name.as_bytes(), &mut buf)? {
                return Err(CatalogError::ModelNotFound);
            }
            let descriptor = Descriptor::parse(&buf)?;
            for ix in descriptor.indexes() {
                BTree::open(p, ix.root())?.destroy(p)?;
            }
            BTree::open(p, descriptor.root)?.destroy(p)?;
            catalog.delete(p, name.as_bytes())?;
            Ok(())
        })
    }

    /// Creates an index on `model` over `fields` and fills it from the
    /// existing documents, as one pager operation (ADR 0014, decision 7). Any
    /// error aborts it, so the file is left as it was (same page count,
    /// nothing logged). Does not sync.
    ///
    /// Each document gets one entry `enc(fields) ++ _id` with an empty value.
    /// The backfill re-seeks the model tree once per document (ADR 0013).
    ///
    /// Later [`Database::insert`], [`Database::replace`] and
    /// [`Database::delete`] keep the index in step, and so do the query write
    /// paths (`update_many`, `update_one`, `delete_many`).
    ///
    ///
    /// Joins an open transaction ([`Database::begin`]) and commits with it;
    /// without one it is autocommit, one WAL record per call.
    ///
    /// # Errors
    ///
    /// [`CatalogError::InvalidName`] or [`CatalogError::InvalidIndex`] for a
    /// bad spec, [`CatalogError::ModelNotFound`], [`CatalogError::IndexExists`],
    /// [`CatalogError::InvalidIndex`] if the model already has
    /// [`MAX_INDEXES`] indexes, [`CatalogError::DuplicateKey`] (unique index),
    /// [`CatalogError::IndexedArray`], [`CatalogError::IndexKeyTooLarge`], or
    /// a document, pager or tree error.
    pub fn create_index(
        &mut self,
        model: &str,
        name: &str,
        fields: &[&str],
        unique: bool,
    ) -> Result<(), CatalogError> {
        validate_spec(name, fields)?;
        let model_name = ModelName::parse(model)?;
        let catalog = self.catalog;
        self.engine.pager_mut().atomic(|p| {
            let mut buf = Vec::new();
            let descriptor = lookup(catalog, p, &model_name, &mut buf)?;
            if descriptor.index(name).is_some() {
                return Err(CatalogError::IndexExists);
            }
            if descriptor.indexes().count() >= MAX_INDEXES {
                return Err(CatalogError::InvalidIndex("model has too many indexes"));
            }
            let model_tree = BTree::open(p, descriptor.root)?;
            let index_tree = BTree::create(p)?;
            backfill(p, model_tree, index_tree, fields, unique)?;

            let mut inputs: Vec<IndexInput<'_>> =
                descriptor.indexes().map(IndexInput::from).collect();
            inputs.push(IndexInput {
                name,
                fields: IndexFields::Paths(fields),
                unique,
                root: index_tree.root(),
            });
            store_descriptor(p, catalog, &model_name, &descriptor, &inputs)
        })
    }

    /// Drops the index `name` of `model`: frees every page of its tree and
    /// rewrites the model descriptor without it, as one pager operation. Any
    /// error aborts it. Does not sync.
    ///
    ///
    /// Joins an open transaction ([`Database::begin`]) and commits with it;
    /// without one it is autocommit, one WAL record per call.
    ///
    /// # Errors
    ///
    /// [`CatalogError::InvalidName`], [`CatalogError::ModelNotFound`],
    /// [`CatalogError::IndexNotFound`], [`CatalogError::CorruptCatalog`], or a
    /// pager or tree error.
    pub fn drop_index(&mut self, model: &str, name: &str) -> Result<(), CatalogError> {
        let model_name = ModelName::parse(model)?;
        let catalog = self.catalog;
        self.engine.pager_mut().atomic(|p| {
            let mut buf = Vec::new();
            let descriptor = lookup(catalog, p, &model_name, &mut buf)?;
            let ix = descriptor.index(name).ok_or(CatalogError::IndexNotFound)?;
            BTree::open(p, ix.root())?.destroy(p)?;
            let inputs: Vec<IndexInput<'_>> = descriptor
                .indexes()
                .filter(|other| other.name() != name)
                .map(IndexInput::from)
                .collect();
            store_descriptor(p, catalog, &model_name, &descriptor, &inputs)
        })
    }

    /// Calls `f` with each index of `model`, in creation order: name, fields
    /// and `unique` are on the [`IndexRef`]. The view borrows a buffer that is
    /// dropped when this returns.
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
        let descriptor = lookup(self.catalog, self.engine.pager(), &name, &mut buf)?;
        descriptor.indexes().try_for_each(&mut f)
    }

    /// Inserts the document `doc` under `id` in `model`, as one pager
    /// operation. Does not sync.
    ///
    ///
    /// Joins an open transaction ([`Database::begin`]) and commits with it;
    /// without one it is autocommit, one WAL record per call.
    ///
    /// # Errors
    ///
    /// [`CatalogError::DuplicateId`] if `id` exists (the operation aborts, so
    /// the old value is kept), plus the errors of [`Database::replace`] other
    /// than `NotFound`. Every index of the model is updated in the same
    /// operation; see [`Database::replace`] for the index errors.
    pub fn insert(&mut self, model: &str, id: Uuid, doc: &[u8]) -> Result<(), CatalogError> {
        self.put_document(model, id, doc, false)
    }

    /// Replaces the document stored under `id` in `model` with `doc`, as one
    /// pager operation. `doc` must carry the same `_id`. Does not sync.
    ///
    ///
    /// Joins an open transaction ([`Database::begin`]) and commits with it;
    /// without one it is autocommit, one WAL record per call.
    ///
    /// # Errors
    ///
    /// [`CatalogError::InvalidName`], [`CatalogError::ModelNotFound`],
    /// [`CatalogError::Document`] if `doc` is not a valid document,
    /// [`CatalogError::IdMismatch`] if its `_id` is not `id`,
    /// [`CatalogError::Validation`] against the model schema,
    /// [`CatalogError::NotFound`] if `id` does not exist,
    /// [`CatalogError::DuplicateKey`] (unique index),
    /// [`CatalogError::IndexedArray`], [`CatalogError::IndexKeyTooLarge`], or
    /// a pager or tree error. Any error aborts the operation, indexes
    /// included. An index whose key does not change is not written.
    pub fn replace(&mut self, model: &str, id: Uuid, doc: &[u8]) -> Result<(), CatalogError> {
        self.put_document(model, id, doc, true)
    }

    /// Shared by insert and replace: parse, check `_id`, validate, then `put`
    /// and update the indexes (ADR 0014, decision 6). The `put` tells whether
    /// the key existed. If that disagrees with `replace`, the error aborts the
    /// operation and undoes the write. The old document is read only when the
    /// model has indexes and this is a replace.
    fn put_document(
        &mut self,
        model: &str,
        id: Uuid,
        doc: &[u8],
        replace: bool,
    ) -> Result<(), CatalogError> {
        self.write_model(model, |p, m| {
            check_document(m.schema, id, doc)?;
            let indexes = m.index_list();
            let mut old = Vec::new();
            let has_old = if replace && !indexes.is_empty() {
                let found = m.tree.get(p, id.as_bytes(), &mut old)?;
                if !found {
                    return Err(CatalogError::NotFound);
                }
                true
            } else {
                false
            };
            let existed = m.tree.put(p, id.as_bytes(), doc)?;
            match (existed, replace) {
                (true, false) => return Err(CatalogError::DuplicateId),
                (false, true) => return Err(CatalogError::NotFound),
                _ => {}
            }
            maintain(
                p,
                &indexes,
                id.as_bytes(),
                has_old.then_some(old.as_slice()),
                Some(doc),
            )
        })
    }

    /// Runs `f` on the pager and the tree of `model`, as one pager operation
    /// (`Pager::atomic`). The catalog is read once, then `f` gets the model's
    /// tree and borrowed schema ([`ModelRef`]). Any error from `f` aborts the
    /// whole operation. Does not sync.
    ///
    /// This is the write hook of the query layer (ADR 0013): it lets a write
    /// loop use [`BTree::range`] and the pager directly, which
    /// [`Database::scan`] (`&self`) cannot.
    ///
    ///
    /// Joins an open transaction ([`Database::begin`]) and commits with it;
    /// without one it is autocommit, one WAL record per call.
    ///
    /// # Errors
    ///
    /// [`CatalogError::InvalidName`], [`CatalogError::ModelNotFound`],
    /// [`CatalogError::CorruptCatalog`] or a tree error (all converted into
    /// `E`), a pager error, or whatever `f` returns.
    pub(crate) fn write_model<R, E>(
        &mut self,
        model: &str,
        f: impl FnOnce(&mut Pager, ModelRef<'_>) -> Result<R, E>,
    ) -> Result<R, E>
    where
        E: From<CatalogError> + From<PagerError>,
    {
        let name = ModelName::parse(model).map_err(E::from)?;
        let catalog = self.catalog;
        self.engine.pager_mut().atomic(|p| {
            let mut buf = Vec::new();
            let descriptor = lookup(catalog, p, &name, &mut buf).map_err(E::from)?;
            let tree = BTree::open(p, descriptor.root)
                .map_err(CatalogError::from)
                .map_err(E::from)?;
            f(
                p,
                ModelRef {
                    tree,
                    schema: descriptor.schema,
                    indexes: descriptor.indexes,
                },
            )
        })
    }

    /// Runs `f` with the pager and the tree, schema and indexes of `model`:
    /// the read-only twin of [`Database::write_model`] (ADR 0014, decision
    /// 10). It is not an atomic operation and writes nothing. `f` can open an
    /// index cursor and look documents up, because both only borrow `&dyn PageRead`.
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
        let pager = self.engine.pager();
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
        let pager = self.engine.pager();
        let root = lookup(self.catalog, pager, &name, out)?.root;
        out.clear();
        Ok(BTree::open(pager, root)?.get(pager, id.as_bytes(), out)?)
    }

    /// Deletes the document stored under `id` in `model` and its entry in
    /// every index, as one pager operation. Returns whether it existed. Does
    /// not sync. The document is read only when the model has indexes.
    ///
    ///
    /// Joins an open transaction ([`Database::begin`]) and commits with it;
    /// without one it is autocommit, one WAL record per call.
    ///
    /// # Errors
    ///
    /// [`CatalogError::InvalidName`], [`CatalogError::ModelNotFound`],
    /// [`CatalogError::CorruptCatalog`], or a document, pager or tree error.
    pub fn delete(&mut self, model: &str, id: Uuid) -> Result<bool, CatalogError> {
        self.write_model(model, |p, m| {
            let indexes = m.index_list();
            if indexes.is_empty() {
                return Ok(m.tree.delete(p, id.as_bytes())?);
            }
            let mut old = Vec::new();
            if !m.tree.get(p, id.as_bytes(), &mut old)? {
                return Ok(false);
            }
            maintain(p, &indexes, id.as_bytes(), Some(&old), None)?;
            Ok(m.tree.delete(p, id.as_bytes())?)
        })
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
        &'a self,
        model: &str,
        lower: Bound<&'a [u8]>,
        upper: Bound<&'a [u8]>,
        dir: Direction,
    ) -> Result<BTreeScan<'a>, CatalogError> {
        let name = ModelName::parse(model)?;
        let mut buf = Vec::new();
        let root = lookup(self.catalog, self.engine.pager(), &name, &mut buf)?.root;
        let tree = self.engine.open_tree(root)?;
        Ok(self.engine.scan(tree, lower, upper, dir)?)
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
        let mut cursor = self.engine.scan(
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
    /// The returned [`TreeStats`] sum all trees: index leaf and internal pages
    /// are in `node_pages`, and index entries are in `entries` next to the
    /// documents and catalog entries.
    ///
    /// # Errors
    ///
    /// [`CatalogError::Engine`] for a violation, [`CatalogError::CorruptCatalog`]
    /// for an index that does not match its model, or the errors of
    /// [`Database::models`].
    pub fn verify(&self) -> Result<TreeStats, CatalogError> {
        let pager = self.engine.pager();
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

    /// The engine under the database.
    #[must_use]
    pub const fn engine(&self) -> &BTreeEngine {
        &self.engine
    }

    /// The engine under the database, mutably (for raw writes into model
    /// trees, the sync mode, or a checkpoint).
    pub const fn engine_mut(&mut self) -> &mut BTreeEngine {
        &mut self.engine
    }
}
