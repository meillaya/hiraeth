//! End-to-end local pipeline test: temp cache root, tiny fixture, no network.

use std::io::Cursor;

use hiraeth_covers::cache::CoverCache;
use hiraeth_covers::pipeline::{
    BackfillInput, CoverAsset, CoverJobInput, CoverPipeline, PersistedCover,
};
use hiraeth_covers::policy::CoverFormat;
use image::{DynamicImage, ImageBuffer, ImageFormat, Rgb, RgbImage};
use tempfile::tempdir;

fn fixture() -> Vec<u8> {
    let image: RgbImage = ImageBuffer::from_fn(800, 1200, |x, y| {
        Rgb([(x * 255 / 799) as u8, 80, (y * 255 / 1199) as u8])
    });
    let mut cursor = Cursor::new(Vec::new());
    DynamicImage::ImageRgb8(image)
        .write_to(&mut cursor, ImageFormat::Png)
        .expect("encode fixture");
    cursor.into_inner()
}

fn image_dimensions(path: &std::path::Path) -> (u32, u32) {
    image::ImageReader::open(path)
        .expect("open variant")
        .with_guessed_format()
        .expect("guess variant format")
        .into_dimensions()
        .expect("read variant dimensions")
}

#[test]
fn local_pipeline_writes_original_and_six_variants_and_is_idempotent() {
    let cache_root = tempdir().expect("temp cache root");
    let cache = CoverCache::new(cache_root.path());
    let fixture = fixture();
    assert!(fixture.len() < 200_000, "fixture should stay small");
    let asset = CoverAsset::new(
        "work-e2e",
        "edition-e2e",
        CoverFormat::Paperback,
        "https://covers.example.test/e2e.png",
    )
    .with_bytes(fixture);
    let job: CoverJobInput = BackfillInput::new([asset.clone()]).into();
    let pipeline = CoverPipeline::new(&cache);

    let mut persisted: Vec<PersistedCover> = Vec::new();
    let first = pipeline.run(job.clone(), |record| {
        persisted.push(record.clone());
        Ok(())
    });

    assert_eq!(first.assets, 1);
    assert_eq!(first.processed, 1);
    assert_eq!(first.originals_written, 1);
    assert_eq!(first.variants_written, 6);
    assert!(first.bytes_written > 0);
    assert_eq!(first.failed, 0);
    assert_eq!(first.failures, Vec::new());
    assert_eq!(first.persisted, 1);
    assert_eq!(persisted.len(), 1);

    let files = cache.list_files().expect("list cache");
    assert_eq!(files.len(), 7, "one original plus six variants");
    assert_eq!(
        files
            .iter()
            .filter(|entry| entry.path.extension().is_some_and(|ext| ext == "webp"))
            .count(),
        3
    );
    assert_eq!(
        files
            .iter()
            .filter(|entry| entry.path.extension().is_some_and(|ext| ext == "jpg"))
            .count(),
        3
    );

    let record = &persisted[0];
    assert_eq!(record.variants.len(), 6);
    let mut dimensions = record
        .variants
        .iter()
        .map(|variant| {
            (
                variant.format,
                variant.requested_width,
                variant.width,
                variant.height,
            )
        })
        .collect::<Vec<_>>();
    dimensions.sort_by_key(|(format, requested_width, _, _)| (*format, *requested_width));
    assert_eq!(dimensions.len(), 6);
    for (format, requested_width, width, height) in dimensions {
        assert_eq!(width, requested_width);
        assert_eq!(height, width * 3 / 2);
        let matching = record
            .variants
            .iter()
            .find(|variant| variant.format == format && variant.requested_width == requested_width)
            .expect("variant");
        assert_eq!(
            image_dimensions(&matching.path),
            (matching.width, matching.height)
        );
    }

    // The second pass reuses the same source URL and bytes. It must not write
    // any original, variant, or upload.
    let second = pipeline.run(job, |_record| Ok(()));
    assert_eq!(second.processed, 1);
    assert_eq!(second.originals_written, 0);
    assert_eq!(second.variants_written, 0);
    assert_eq!(second.bytes_written, 0);
    assert_eq!(second.uploads, 0);
    assert_eq!(cache.list_files().expect("list cache").len(), 7);
}
