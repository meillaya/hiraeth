//! Typed cover jobs and the cache/variant/upload pipeline.
//!
//! The pipeline owns no database writes. Callers pass asset descriptors and a
//! persistence callback; a future `hiraeth-store` integration can turn the
//! [`PersistedCover`] records into asset rows without coupling this crate to
//! SQLite. Jobs are idempotent: unchanged originals and variants report zero
//! writes, so a repeated backfill is cheap.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use serde::Serialize;

use time::Date;

use crate::cache::{CacheError, CoverCache, WrittenFile, content_type_for_name};
use crate::policy::{CoverFormat, TakedownState};
use crate::store::{CoverStore, S3Store, StoreError};
use crate::variants::{CoverVariant, VariantError, VariantLimits, generate_variants_with_limits};

/// Which cover job is being run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CoverJobKind {
    Backfill,
    Variants,
    Refresh,
}

impl fmt::Display for CoverJobKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Backfill => f.write_str("backfill"),
            Self::Variants => f.write_str("variants"),
            Self::Refresh => f.write_str("refresh"),
        }
    }
}

/// One cover asset supplied by a catalog job.
///
/// `source_bytes` is the fetched publisher body. A worker can leave it `None`
/// for a variant-only pass and let the content-addressed cache supply the
/// original.
#[derive(Debug, Clone)]
pub struct CoverAsset {
    pub work_id: String,
    pub edition_id: String,
    pub format: CoverFormat,
    pub published_on: Option<Date>,
    pub takedown_state: TakedownState,
    pub source_url: String,
    pub source_bytes: Option<Vec<u8>>,
    /// Recorded cache path from the catalog row, when one exists. The pipeline
    /// still resolves the authoritative path through [`CoverCache`].
    pub cached_path: Option<PathBuf>,
}

impl CoverAsset {
    #[must_use]
    pub fn new(
        work_id: impl Into<String>,
        edition_id: impl Into<String>,
        format: CoverFormat,
        source_url: impl Into<String>,
    ) -> Self {
        Self {
            work_id: work_id.into(),
            edition_id: edition_id.into(),
            format,
            published_on: None,
            takedown_state: TakedownState::Visible,
            source_url: source_url.into(),
            source_bytes: None,
            cached_path: None,
        }
    }

    #[must_use]
    pub fn with_bytes(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        self.source_bytes = Some(bytes.into());
        self
    }

    #[must_use]
    pub fn with_published_on(mut self, published_on: Date) -> Self {
        self.published_on = Some(published_on);
        self
    }

    #[must_use]
    pub fn with_optional_published_on(mut self, published_on: Option<Date>) -> Self {
        self.published_on = published_on;
        self
    }

    #[must_use]
    pub fn with_takedown_state(mut self, takedown_state: TakedownState) -> Self {
        self.takedown_state = takedown_state;
        self
    }

    #[must_use]
    pub fn with_cached_path(mut self, cached_path: impl Into<PathBuf>) -> Self {
        self.cached_path = Some(cached_path.into());
        self
    }
}

/// Input for the boot/import backfill: ensure originals and variants exist.
#[derive(Debug, Clone, Default)]
pub struct BackfillInput {
    pub assets: Vec<CoverAsset>,
}

impl BackfillInput {
    #[must_use]
    pub fn new(assets: impl IntoIterator<Item = CoverAsset>) -> Self {
        Self {
            assets: assets.into_iter().collect(),
        }
    }
}

/// Input for a variants-only pass. Missing originals may be filled from the
/// descriptor bytes before rendering.
#[derive(Debug, Clone, Default)]
pub struct VariantInput {
    pub assets: Vec<CoverAsset>,
}

impl VariantInput {
    #[must_use]
    pub fn new(assets: impl IntoIterator<Item = CoverAsset>) -> Self {
        Self {
            assets: assets.into_iter().collect(),
        }
    }
}

/// Input for the weekly refresh. `force` prefers freshly supplied source bytes
/// over an existing cached original; identical bytes still write nothing.
#[derive(Debug, Clone, Default)]
pub struct RefreshInput {
    pub assets: Vec<CoverAsset>,
    pub force: bool,
}

impl RefreshInput {
    #[must_use]
    pub fn new(assets: impl IntoIterator<Item = CoverAsset>) -> Self {
        Self {
            assets: assets.into_iter().collect(),
            force: false,
        }
    }

    #[must_use]
    pub fn with_force(mut self, force: bool) -> Self {
        self.force = force;
        self
    }
}

/// Typed job input.
#[derive(Debug, Clone)]
pub enum CoverJobInput {
    Backfill(BackfillInput),
    Variants(VariantInput),
    Refresh(RefreshInput),
}

impl CoverJobInput {
    #[must_use]
    pub fn kind(&self) -> CoverJobKind {
        match self {
            Self::Backfill(_) => CoverJobKind::Backfill,
            Self::Variants(_) => CoverJobKind::Variants,
            Self::Refresh(_) => CoverJobKind::Refresh,
        }
    }

    #[must_use]
    pub fn assets(&self) -> &[CoverAsset] {
        match self {
            Self::Backfill(input) => &input.assets,
            Self::Variants(input) => &input.assets,
            Self::Refresh(input) => &input.assets,
        }
    }

    fn force(&self) -> bool {
        match self {
            Self::Refresh(input) => input.force,
            Self::Backfill(_) | Self::Variants(_) => false,
        }
    }
}

impl From<BackfillInput> for CoverJobInput {
    fn from(input: BackfillInput) -> Self {
        Self::Backfill(input)
    }
}

impl From<VariantInput> for CoverJobInput {
    fn from(input: VariantInput) -> Self {
        Self::Variants(input)
    }
}

impl From<RefreshInput> for CoverJobInput {
    fn from(input: RefreshInput) -> Self {
        Self::Refresh(input)
    }
}

/// Metadata handed to the persistence callback for one processed asset.
#[derive(Debug, Clone, PartialEq)]
pub struct PersistedCover {
    pub job: CoverJobKind,
    pub work_id: String,
    pub edition_id: String,
    pub format: CoverFormat,
    pub published_on: Option<Date>,
    pub source_url: String,
    pub source_key: String,
    pub public_url: String,
    pub original: WrittenFile,
    pub variants: Vec<CoverVariant>,
}

/// Error returned by the persistence callback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistenceError {
    message: String,
}

impl PersistenceError {
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for PersistenceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PersistenceError {}

/// Stage where one asset failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureStage {
    Validate,
    MissingSource,
    Fetch,
    WriteOriginal,
    RenderVariants,
    Upload,
    Persist,
}

/// One per-asset failure. A failure never aborts the rest of the batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PipelineFailure {
    pub work_id: String,
    pub edition_id: String,
    pub stage: FailureStage,
    pub message: String,
}

/// Counts and bytes produced by one job.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct PipelineSummary {
    pub job: Option<CoverJobKind>,
    pub assets: usize,
    pub processed: usize,
    pub skipped: usize,
    pub failed: usize,
    pub originals_written: usize,
    pub variants_written: usize,
    pub uploads: usize,
    pub bytes_written: u64,
    pub uploaded_bytes: u64,
    pub persisted: usize,
    pub failures: Vec<PipelineFailure>,
}

/// Pipeline construction failures (store configuration).
#[derive(Debug)]
pub enum PipelineError {
    Store(StoreError),
}

impl fmt::Display for PipelineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(error) => write!(f, "cover pipeline store error: {error}"),
        }
    }
}

impl std::error::Error for PipelineError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(error) => Some(error),
        }
    }
}

impl From<StoreError> for PipelineError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

/// Callback used to obtain publisher cover bytes when the worker has no
/// pre-fetched body. Implementations must enforce their own URL policy; the
/// pipeline never invents bytes and never hotlinks a remote URL.
pub trait SourceFetcher: Send + Sync {
    fn fetch(&self, source_url: &str) -> Result<Vec<u8>, String>;
}

impl<F> SourceFetcher for F
where
    F: Fn(&str) -> Result<Vec<u8>, String> + Send + Sync,
{
    fn fetch(&self, source_url: &str) -> Result<Vec<u8>, String> {
        self(source_url)
    }
}

/// Cache + optional durable store + optional source fetcher + variant limits.
pub struct CoverPipeline<'a> {
    cache: &'a CoverCache,
    store: Option<Arc<dyn CoverStore + 'a>>,
    fetcher: Option<Box<dyn SourceFetcher + 'a>>,
    limits: VariantLimits,
}

impl<'a> CoverPipeline<'a> {
    #[must_use]
    pub fn new(cache: &'a CoverCache) -> Self {
        Self {
            cache,
            store: None,
            fetcher: None,
            limits: VariantLimits::default(),
        }
    }

    /// Adds a source fetcher for assets without supplied or cached bytes.
    #[must_use]
    pub fn with_fetcher<F: SourceFetcher + 'a>(mut self, fetcher: F) -> Self {
        self.fetcher = Some(Box::new(fetcher));
        self
    }

    /// Adds a durable store. A `head` check skips objects whose durable copy
    /// already has the expected size, so a repeated idempotent pass uploads
    /// nothing while a cold store still receives an existing local cache.
    #[must_use]
    pub fn with_store<S: CoverStore + 'a>(self, store: S) -> Self {
        self.with_shared_store(Arc::new(store))
    }

    /// Adds a store already shared with the server or another worker.
    #[must_use]
    pub fn with_shared_store(mut self, store: Arc<dyn CoverStore + 'a>) -> Self {
        self.store = Some(store);
        self
    }

    /// Reads the existing R2 environment names and enables uploads when set.
    pub fn from_env(cache: &'a CoverCache) -> Result<Self, PipelineError> {
        let mut pipeline = Self::new(cache);
        if let Some(store) = S3Store::from_env()? {
            pipeline.store = Some(Arc::new(store));
        }
        Ok(pipeline)
    }

    #[must_use]
    pub fn with_limits(mut self, limits: VariantLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Processes every visible asset and returns counts and bytes.
    ///
    /// The callback runs once per successfully cached asset, including an
    /// idempotent pass with zero writes, so a store integration can persist
    /// current paths/URLs. Callback errors are collected, not fatal.
    pub fn run<F>(&self, job: CoverJobInput, mut persist: F) -> PipelineSummary
    where
        F: FnMut(&PersistedCover) -> Result<(), PersistenceError>,
    {
        let kind = job.kind();
        let force = job.force();
        let assets = job.assets();
        let mut summary = PipelineSummary {
            job: Some(kind),
            assets: assets.len(),
            ..PipelineSummary::default()
        };

        for asset in assets {
            if !asset.takedown_state.is_visible() {
                summary.skipped += 1;
                continue;
            }

            match self.process_asset(asset, kind, force, &mut summary) {
                Ok(record) => {
                    summary.processed += 1;
                    match persist(&record) {
                        Ok(()) => summary.persisted += 1,
                        Err(error) => {
                            record_failure(
                                &mut summary,
                                asset,
                                FailureStage::Persist,
                                error.to_string(),
                            );
                        }
                    }
                }
                Err((stage, message)) => {
                    record_failure(&mut summary, asset, stage, message);
                }
            }
        }

        summary
    }

    fn fetch_source(&self, source_url: &str) -> Result<Vec<u8>, (FailureStage, String)> {
        let Some(fetcher) = self.fetcher.as_deref() else {
            return Err((
                FailureStage::MissingSource,
                "no cached original, supplied bytes, or source fetcher".to_owned(),
            ));
        };
        fetcher.fetch(source_url).map_err(|error| {
            (
                FailureStage::Fetch,
                format!("cover source fetch failed: {error}"),
            )
        })
    }

    fn process_asset(
        &self,
        asset: &CoverAsset,
        kind: CoverJobKind,
        force: bool,
        summary: &mut PipelineSummary,
    ) -> Result<PersistedCover, (FailureStage, String)> {
        let source_key = self.cache.content_key(&asset.source_url).map_err(|error| {
            (
                FailureStage::Validate,
                format!("invalid cover source URL: {error}"),
            )
        })?;

        let cached = self
            .cache
            .read_original(&asset.source_url)
            .map_err(|error| (FailureStage::MissingSource, error.to_string()))?;

        let bytes = if force {
            match asset.source_bytes.clone() {
                Some(bytes) => bytes,
                None => match self.fetch_source(&asset.source_url) {
                    Ok(bytes) => bytes,
                    Err(fetch_error) => cached.ok_or(fetch_error)?,
                },
            }
        } else {
            match cached.or_else(|| asset.source_bytes.clone()) {
                Some(bytes) => bytes,
                None => self.fetch_source(&asset.source_url)?,
            }
        };

        // Validate and render first: corrupt source bytes must not create a
        // cache original that the policy could then expose.
        let variants =
            generate_variants_with_limits(self.cache, &asset.source_url, &bytes, &self.limits)
                .map_err(|error| (FailureStage::RenderVariants, error.to_string()))?;
        for variant in &variants {
            if variant.written {
                summary.variants_written += 1;
                summary.bytes_written += variant.bytes;
            }
        }

        let original = self
            .cache
            .store_original(&asset.source_url, &bytes)
            .map_err(|error| (FailureStage::WriteOriginal, error.to_string()))?;
        if original.file.written {
            summary.originals_written += 1;
            summary.bytes_written += original.file.bytes;
        }

        if let Some(store) = self.store.as_deref()
            && store.configured()
        {
            if let Err((stage, message)) = self.ensure_uploaded(
                store,
                &original.file.object_key,
                &bytes,
                content_type_for_name(&original.file.name),
                original.file.bytes,
                summary,
            ) {
                record_failure(summary, asset, stage, message);
            }
            for variant in &variants {
                let body = match std::fs::read(&variant.path) {
                    Ok(body) => body,
                    Err(error) => {
                        record_failure(
                            summary,
                            asset,
                            FailureStage::Upload,
                            format!("read {} for upload: {error}", variant.path.display()),
                        );
                        continue;
                    }
                };
                if let Err((stage, message)) =
                    self.ensure_uploaded_variant(store, variant, &body, summary)
                {
                    record_failure(summary, asset, stage, message);
                }
            }
        }

        Ok(PersistedCover {
            job: kind,
            work_id: asset.work_id.clone(),
            edition_id: asset.edition_id.clone(),
            format: asset.format.clone(),
            published_on: asset.published_on,
            source_url: asset.source_url.clone(),
            source_key,
            public_url: original.file.public_url.clone(),
            original: original.file,
            variants,
        })
    }

    fn ensure_uploaded(
        &self,
        store: &dyn CoverStore,
        key: &str,
        body: &[u8],
        content_type: &str,
        bytes: u64,
        summary: &mut PipelineSummary,
    ) -> Result<(), (FailureStage, String)> {
        if let Ok(Some(metadata)) = store.head(key)
            && metadata.size == bytes
        {
            return Ok(());
        }
        store
            .put(key, body, content_type)
            .map_err(|error| (FailureStage::Upload, format!("upload {key}: {error}")))?;
        summary.uploads += 1;
        summary.uploaded_bytes += bytes;
        Ok(())
    }

    fn ensure_uploaded_variant(
        &self,
        store: &dyn CoverStore,
        variant: &CoverVariant,
        body: &[u8],
        summary: &mut PipelineSummary,
    ) -> Result<(), (FailureStage, String)> {
        self.ensure_uploaded(
            store,
            &variant.object_key,
            body,
            variant.format.mime_type(),
            variant.bytes,
            summary,
        )
    }
}

fn record_failure(
    summary: &mut PipelineSummary,
    asset: &CoverAsset,
    stage: FailureStage,
    message: String,
) {
    summary.failed += 1;
    summary.failures.push(PipelineFailure {
        work_id: asset.work_id.clone(),
        edition_id: asset.edition_id.clone(),
        stage,
        message,
    });
}

/// Cache error convenience for callers that want to classify job failures.
impl From<CacheError> for PipelineFailure {
    fn from(error: CacheError) -> Self {
        Self {
            work_id: String::new(),
            edition_id: String::new(),
            stage: FailureStage::Validate,
            message: error.to_string(),
        }
    }
}

/// Variant error convenience for callers that want to classify job failures.
impl From<VariantError> for PipelineFailure {
    fn from(error: VariantError) -> Self {
        Self {
            work_id: String::new(),
            edition_id: String::new(),
            stage: FailureStage::RenderVariants,
            message: error.to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::CoverCache;
    use crate::store::LocalStore;
    use image::{DynamicImage, ImageBuffer, ImageFormat, Rgb, RgbImage};
    use std::io::Cursor;
    use tempfile::tempdir;

    const SOURCE: &str = "https://covers.example.test/pipeline.png";

    fn fixture() -> Vec<u8> {
        let image: RgbImage = ImageBuffer::from_fn(800, 1200, |x, y| {
            Rgb([(x % 251) as u8, (y % 241) as u8, ((x + y) % 239) as u8])
        });
        let mut cursor = Cursor::new(Vec::new());
        DynamicImage::ImageRgb8(image)
            .write_to(&mut cursor, ImageFormat::Png)
            .unwrap();
        cursor.into_inner()
    }

    fn asset() -> CoverAsset {
        CoverAsset::new("work-1", "edition-1", CoverFormat::Paperback, SOURCE).with_bytes(fixture())
    }

    #[test]
    fn backfill_writes_original_and_six_variants_then_is_idempotent() {
        let root = tempdir().unwrap();
        let cache = CoverCache::new(root.path());
        let pipeline = CoverPipeline::new(&cache);

        let mut persisted = Vec::new();
        let first = pipeline.run(BackfillInput::new([asset()]).into(), |record| {
            persisted.push(record.clone());
            Ok(())
        });

        assert_eq!(first.assets, 1);
        assert_eq!(first.processed, 1);
        assert_eq!(first.originals_written, 1);
        assert_eq!(first.variants_written, 6);
        assert!(first.bytes_written > 0);
        assert_eq!(first.failures, Vec::new());
        assert_eq!(first.persisted, 1);
        assert_eq!(persisted.len(), 1);
        assert_eq!(persisted[0].variants.len(), 6);
        assert_eq!(cache.list_files().unwrap().len(), 7);

        let second = pipeline.run(BackfillInput::new([asset()]).into(), |_record| Ok(()));
        assert_eq!(second.originals_written, 0);
        assert_eq!(second.variants_written, 0);
        assert_eq!(second.bytes_written, 0);
        assert_eq!(second.uploads, 0);
        assert_eq!(cache.list_files().unwrap().len(), 7);
    }

    #[test]
    fn variant_job_uses_the_cached_original_without_source_bytes() {
        let root = tempdir().unwrap();
        let cache = CoverCache::new(root.path());
        let pipeline = CoverPipeline::new(&cache);
        pipeline.run(BackfillInput::new([asset()]).into(), |_| Ok(()));

        let variant_only = CoverAsset::new("work-1", "edition-1", CoverFormat::Paperback, SOURCE);
        let summary = pipeline.run(VariantInput::new([variant_only]).into(), |_| Ok(()));
        assert_eq!(summary.processed, 1);
        assert_eq!(summary.originals_written, 0);
        assert_eq!(summary.variants_written, 0);
    }

    #[test]
    fn hidden_assets_are_skipped_and_persist_errors_are_collected() {
        let root = tempdir().unwrap();
        let cache = CoverCache::new(root.path());
        let pipeline = CoverPipeline::new(&cache);

        let hidden = asset().with_takedown_state(TakedownState::Takedown);
        let visible = CoverAsset::new(
            "work-2",
            "edition-2",
            CoverFormat::Ebook,
            "https://covers.example.test/ebook.png",
        )
        .with_bytes(fixture());

        let summary = pipeline.run(BackfillInput::new([hidden, visible]).into(), |_record| {
            Err(PersistenceError::new("database unavailable"))
        });
        assert_eq!(summary.assets, 2);
        assert_eq!(summary.skipped, 1);
        assert_eq!(summary.processed, 1);
        assert_eq!(summary.persisted, 0);
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.failures[0].stage, FailureStage::Persist);
    }

    #[test]
    fn uploads_only_new_files_to_the_configured_store() {
        let cache_root = tempdir().unwrap();
        let store_root = tempdir().unwrap();
        let cache = CoverCache::new(cache_root.path());
        let pipeline = CoverPipeline::new(&cache).with_store(LocalStore::new(store_root.path()));

        let first = pipeline.run(BackfillInput::new([asset()]).into(), |_| Ok(()));
        assert_eq!(first.uploads, 7);
        assert_eq!(first.uploaded_bytes, first.bytes_written);
        assert_eq!(
            LocalStore::new(store_root.path())
                .list_manifest("covers/cache/")
                .unwrap()
                .len(),
            7
        );

        let second = pipeline.run(BackfillInput::new([asset()]).into(), |_| Ok(()));
        assert_eq!(second.uploads, 0);
        assert_eq!(second.bytes_written, 0);
    }

    #[test]
    fn missing_source_bytes_and_cache_fail_without_aborting_the_batch() {
        let root = tempdir().unwrap();
        let cache = CoverCache::new(root.path());
        let pipeline = CoverPipeline::new(&cache);
        let missing = CoverAsset::new(
            "work-1",
            "edition-missing",
            CoverFormat::Paperback,
            "https://covers.example.test/missing.png",
        );
        let good = CoverAsset::new(
            "work-2",
            "edition-good",
            CoverFormat::Paperback,
            "https://covers.example.test/good.png",
        )
        .with_bytes(fixture());

        let summary = pipeline.run(BackfillInput::new([missing, good]).into(), |_| Ok(()));
        assert_eq!(summary.assets, 2);
        assert_eq!(summary.processed, 1);
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.failures[0].stage, FailureStage::MissingSource);
    }

    #[test]
    fn corrupt_source_does_not_create_a_cache_original() {
        let root = tempdir().unwrap();
        let cache = CoverCache::new(root.path());
        let pipeline = CoverPipeline::new(&cache);
        let corrupt = CoverAsset::new(
            "work-1",
            "edition-corrupt",
            CoverFormat::Paperback,
            "https://covers.example.test/corrupt.png",
        )
        .with_bytes(b"not an image".to_vec());

        let summary = pipeline.run(BackfillInput::new([corrupt]).into(), |_| Ok(()));
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.failures[0].stage, FailureStage::RenderVariants);
        assert!(cache.list_files().unwrap().is_empty());
    }

    #[test]
    fn fetches_missing_source_bytes_through_the_callback() {
        let root = tempdir().unwrap();
        let cache = CoverCache::new(root.path());
        let pipeline = CoverPipeline::new(&cache).with_fetcher(|url: &str| {
            assert_eq!(url, SOURCE);
            Ok(fixture())
        });
        let fetched = CoverAsset::new("work-1", "edition-1", CoverFormat::Paperback, SOURCE);

        let summary = pipeline.run(BackfillInput::new([fetched]).into(), |_| Ok(()));
        assert_eq!(summary.processed, 1);
        assert_eq!(summary.originals_written, 1);
        assert_eq!(summary.variants_written, 6);
        assert_eq!(summary.failures, Vec::new());
    }
}
