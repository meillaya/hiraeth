//! Pre-seed validation gate for a provider dataset.
//!
//! Findings are deterministic, sorted, and blocking: an empty vector means the
//! dataset may be staged. Coverage gaps that the governed corpus deliberately
//! carries (for example a missing ISBN with a recorded reason) are reported by
//! [`coverage_report`] instead of being silently discarded.

use crate::normalize::{
    IdentityKind, clean_optional, clean_text, edition_slug, normalize_isbn13, normalize_iso_date,
    select_identity,
};
use crate::record::{Dataset, FieldSource, ProviderPermissions, Record};
use crate::url::{host_is_allowed, is_private_host, normalize_host, parse_https, parse_https_host};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// Displayed fields accepted by the dataset schema.
pub const ALLOWED_DISPLAYED_FIELDS: [&str; 21] = [
    "title",
    "subtitle",
    "contributors",
    "publisher",
    "imprint",
    "format",
    "published_on",
    "isbn_13",
    "cover",
    "source_url",
    "description",
    "synopsis",
    "editorial_praise",
    "storefront_url",
    "review_links",
    "original_title",
    "original_language_code",
    "subjects",
    "language_code",
    "page_count",
    "dimensions",
];

/// Fields that carry richer metadata and therefore need field-level provenance.
const RICH_METADATA_FIELDS: [&str; 6] = [
    "original_title",
    "original_language_code",
    "subjects",
    "language_code",
    "page_count",
    "dimensions",
];

const APPROVED_FIELD_SOURCE_TYPES: [&str; 2] = ["publisher_dataset", "publisher_official_page"];

/// Stable finding codes. Never rename an existing value; add a new one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingCode {
    DatasetProviderRequired,
    DatasetProviderInvalid,
    DatasetRetrievedAtRequired,
    DatasetRetrievedAtInvalid,
    DatasetLicenseNoteRequired,
    DatasetRecordsEmpty,
    DatasetProviderPermissionsRequired,
    DatasetRecordCountBelowExpected,
    DatasetDuplicateProvider,
    PermissionsProviderRequired,
    PermissionsProviderMismatch,
    PermissionsSourceUrlsRequired,
    PermissionsSourceUriInvalid,
    PermissionsSourceUriHostNotAllowed,
    PermissionsSourceUriPrivateHost,
    PermissionsSourceHostsRequired,
    PermissionsSourceHostInvalid,
    PermissionsSourceHostPrivate,
    PermissionsCoverHostsRequired,
    PermissionsCoverHostsNotAllowed,
    PermissionsCoverHostInvalid,
    PermissionsCoverHostPrivate,
    PermissionsCoverCachePolicyRequired,
    PermissionsCoverCachePolicyUnsupported,
    PermissionsPermissionBasisRequired,
    PermissionsExcludedContentRequired,
    PermissionsTakedownContactRequired,
    PermissionsNotLegalAdviceRequired,
    PermissionsNotLegalAdviceInvalid,
    RecordSourceUriRequired,
    RecordSourceUriInvalid,
    RecordSourceUriHostNotAllowed,
    RecordSourceUriPrivateHost,
    RecordSourceProductIdRequired,
    RecordProviderMismatch,
    RecordPublisherRequired,
    RecordWorkRequired,
    RecordWorkTitleRequired,
    RecordEditionRequired,
    RecordEditionTitleRequired,
    RecordFormatRequired,
    RecordFormatUnsupported,
    RecordIsbnInvalid,
    RecordIsbnMissingReason,
    RecordPublishedOnInvalid,
    RecordLanguageCodeInvalid,
    RecordPageCountInvalid,
    RecordDimensionsInvalid,
    RecordContributorsRequired,
    RecordContributorNameRequired,
    RecordContributorPlaceholder,
    RecordContributorRoleRequired,
    RecordDisplayedFieldsRequired,
    RecordDisplayedFieldUnsupported,
    RecordDisplayedFieldValueMissing,
    RecordDisplayedFieldSourceMissing,
    RecordRichMetadataSourceMissing,
    RecordFieldSourcesRequired,
    RecordFieldSourceProviderMismatch,
    RecordFieldSourceUriMismatch,
    RecordFieldSourceTypeInvalid,
    RecordFieldSourceRightsBasisRequired,
    RecordCurationRequired,
    RecordCurationNotApproved,
    RecordSourceSkuUnsupported,
    RecordSlugScopeInvalid,
    RecordCoverReasonRequired,
    RecordCoverUrlInvalid,
    RecordCoverHostNotAllowed,
    RecordCoverHostPrivate,
    RecordCoverProviderInvalid,
    RecordCoverRightsBasisRequired,
    RecordCoverRightsBasisInvalid,
    RecordCoverCachePolicyInvalid,
    RecordSeriesTitleRequired,
    RecordSeriesSlugRequired,
    RecordSeriesSlugInvalid,
    RecordSeriesPositionInvalid,
    RecordUrlInvalid,
    RecordUrlHostNotAllowed,
    RecordUrlPrivateHost,
    RecordDuplicateSourceIdentity,
    RecordDuplicateIsbn,
    RecordDuplicateEditionSlug,
}

impl FindingCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DatasetProviderRequired => "dataset_provider_required",
            Self::DatasetProviderInvalid => "dataset_provider_invalid",
            Self::DatasetRetrievedAtRequired => "dataset_retrieved_at_required",
            Self::DatasetRetrievedAtInvalid => "dataset_retrieved_at_invalid",
            Self::DatasetLicenseNoteRequired => "dataset_license_note_required",
            Self::DatasetRecordsEmpty => "dataset_records_empty",
            Self::DatasetProviderPermissionsRequired => "dataset_provider_permissions_required",
            Self::DatasetRecordCountBelowExpected => "dataset_record_count_below_expected",
            Self::DatasetDuplicateProvider => "dataset_duplicate_provider",
            Self::PermissionsProviderRequired => "permissions_provider_required",
            Self::PermissionsProviderMismatch => "permissions_provider_mismatch",
            Self::PermissionsSourceUrlsRequired => "permissions_source_urls_required",
            Self::PermissionsSourceUriInvalid => "permissions_source_uri_invalid",
            Self::PermissionsSourceUriHostNotAllowed => "permissions_source_uri_host_not_allowed",
            Self::PermissionsSourceUriPrivateHost => "permissions_source_uri_private_host",
            Self::PermissionsSourceHostsRequired => "permissions_source_hosts_required",
            Self::PermissionsSourceHostInvalid => "permissions_source_host_invalid",
            Self::PermissionsSourceHostPrivate => "permissions_source_host_private",
            Self::PermissionsCoverHostsRequired => "permissions_cover_hosts_required",
            Self::PermissionsCoverHostsNotAllowed => "permissions_cover_hosts_not_allowed",
            Self::PermissionsCoverHostInvalid => "permissions_cover_host_invalid",
            Self::PermissionsCoverHostPrivate => "permissions_cover_host_private",
            Self::PermissionsCoverCachePolicyRequired => "permissions_cover_cache_policy_required",
            Self::PermissionsCoverCachePolicyUnsupported => {
                "permissions_cover_cache_policy_unsupported"
            }
            Self::PermissionsPermissionBasisRequired => "permissions_permission_basis_required",
            Self::PermissionsExcludedContentRequired => "permissions_excluded_content_required",
            Self::PermissionsTakedownContactRequired => "permissions_takedown_contact_required",
            Self::PermissionsNotLegalAdviceRequired => "permissions_not_legal_advice_required",
            Self::PermissionsNotLegalAdviceInvalid => "permissions_not_legal_advice_invalid",
            Self::RecordSourceUriRequired => "record_source_uri_required",
            Self::RecordSourceUriInvalid => "record_source_uri_invalid",
            Self::RecordSourceUriHostNotAllowed => "record_source_uri_host_not_allowed",
            Self::RecordSourceUriPrivateHost => "record_source_uri_private_host",
            Self::RecordSourceProductIdRequired => "record_source_product_id_required",
            Self::RecordProviderMismatch => "record_provider_mismatch",
            Self::RecordPublisherRequired => "record_publisher_required",
            Self::RecordWorkRequired => "record_work_required",
            Self::RecordWorkTitleRequired => "record_work_title_required",
            Self::RecordEditionRequired => "record_edition_required",
            Self::RecordEditionTitleRequired => "record_edition_title_required",
            Self::RecordFormatRequired => "record_format_required",
            Self::RecordFormatUnsupported => "record_format_unsupported",
            Self::RecordIsbnInvalid => "record_isbn_invalid",
            Self::RecordIsbnMissingReason => "record_isbn_missing_reason",
            Self::RecordPublishedOnInvalid => "record_published_on_invalid",
            Self::RecordLanguageCodeInvalid => "record_language_code_invalid",
            Self::RecordPageCountInvalid => "record_page_count_invalid",
            Self::RecordDimensionsInvalid => "record_dimensions_invalid",
            Self::RecordContributorsRequired => "record_contributors_required",
            Self::RecordContributorNameRequired => "record_contributor_name_required",
            Self::RecordContributorPlaceholder => "record_contributor_placeholder",
            Self::RecordContributorRoleRequired => "record_contributor_role_required",
            Self::RecordDisplayedFieldsRequired => "record_displayed_fields_required",
            Self::RecordDisplayedFieldUnsupported => "record_displayed_field_unsupported",
            Self::RecordDisplayedFieldValueMissing => "record_displayed_field_value_missing",
            Self::RecordDisplayedFieldSourceMissing => "record_displayed_field_source_missing",
            Self::RecordRichMetadataSourceMissing => "record_rich_metadata_source_missing",
            Self::RecordFieldSourcesRequired => "record_field_sources_required",
            Self::RecordFieldSourceProviderMismatch => "record_field_source_provider_mismatch",
            Self::RecordFieldSourceUriMismatch => "record_field_source_uri_mismatch",
            Self::RecordFieldSourceTypeInvalid => "record_field_source_type_invalid",
            Self::RecordFieldSourceRightsBasisRequired => {
                "record_field_source_rights_basis_required"
            }
            Self::RecordCurationRequired => "record_curation_required",
            Self::RecordCurationNotApproved => "record_curation_not_approved",
            Self::RecordSourceSkuUnsupported => "record_source_sku_unsupported",
            Self::RecordSlugScopeInvalid => "record_slug_scope_invalid",
            Self::RecordCoverReasonRequired => "record_cover_reason_required",
            Self::RecordCoverUrlInvalid => "record_cover_url_invalid",
            Self::RecordCoverHostNotAllowed => "record_cover_host_not_allowed",
            Self::RecordCoverHostPrivate => "record_cover_host_private",
            Self::RecordCoverProviderInvalid => "record_cover_provider_invalid",
            Self::RecordCoverRightsBasisRequired => "record_cover_rights_basis_required",
            Self::RecordCoverRightsBasisInvalid => "record_cover_rights_basis_invalid",
            Self::RecordCoverCachePolicyInvalid => "record_cover_cache_policy_invalid",
            Self::RecordSeriesTitleRequired => "record_series_title_required",
            Self::RecordSeriesSlugRequired => "record_series_slug_required",
            Self::RecordSeriesSlugInvalid => "record_series_slug_invalid",
            Self::RecordSeriesPositionInvalid => "record_series_position_invalid",
            Self::RecordUrlInvalid => "record_url_invalid",
            Self::RecordUrlHostNotAllowed => "record_url_host_not_allowed",
            Self::RecordUrlPrivateHost => "record_url_private_host",
            Self::RecordDuplicateSourceIdentity => "record_duplicate_source_identity",
            Self::RecordDuplicateIsbn => "record_duplicate_isbn",
            Self::RecordDuplicateEditionSlug => "record_duplicate_edition_slug",
        }
    }
}

impl std::fmt::Display for FindingCode {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One blocking validation finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub code: FindingCode,
    pub path: String,
    pub message: String,
}

impl Finding {
    pub fn code(&self) -> &'static str {
        self.code.as_str()
    }
}

/// Validation policy knobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ValidationOptions {
    /// The governed corpus writes `Unknown contributor` as an explicit gap that
    /// the web layer suppresses. Strict mode treats it as a placeholder.
    pub allow_unknown_contributor_sentinel: bool,
    /// Optional provider-record floor. Actual counts above the floor are
    /// allowed because providers legitimately publish more records.
    pub expected_record_count: Option<usize>,
}

impl Default for ValidationOptions {
    fn default() -> Self {
        Self {
            allow_unknown_contributor_sentinel: true,
            expected_record_count: None,
        }
    }
}

impl ValidationOptions {
    /// Treat every placeholder-shaped contributor name as a finding.
    pub const fn strict() -> Self {
        Self {
            allow_unknown_contributor_sentinel: false,
            expected_record_count: None,
        }
    }
}

/// Per-dataset coverage information. These are reported gaps, not findings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverageReport {
    pub provider: String,
    pub records: usize,
    pub missing_isbn_with_reason: usize,
    pub missing_isbn_without_reason: usize,
    pub missing_published_on: usize,
    pub missing_cover_with_reason: usize,
    pub missing_cover_without_reason: usize,
    pub missing_storefront_url: usize,
    pub missing_review_links: usize,
    pub structured_missing_fields: usize,
    pub unknown_contributor: usize,
    pub duplicate_source_identities: usize,
}

impl CoverageReport {
    /// Sum of informational gaps; findings are counted separately.
    pub fn total_gaps(&self) -> usize {
        self.missing_isbn_with_reason
            + self.missing_isbn_without_reason
            + self.missing_published_on
            + self.missing_cover_with_reason
            + self.missing_cover_without_reason
            + self.missing_storefront_url
            + self.missing_review_links
            + self.structured_missing_fields
            + self.unknown_contributor
    }
}

/// True for the canonical explicit-unknown contributor sentinel used by the
/// governed corpus and suppressed by `HiraethWeb.CatalogText`.
pub fn is_unknown_contributor_sentinel(name: &str) -> bool {
    matches!(
        clean_text(name).to_lowercase().as_str(),
        "unknown" | "unknown contributor" | "unknown author"
    )
}

/// True for placeholder-shaped contributor names that must never be displayed.
///
/// The governed sentinel is excluded here and handled by the policy option so
/// callers can distinguish an explicit source gap from a fabricated name.
pub fn is_placeholder_contributor(name: &str) -> bool {
    let normalized = clean_text(name).to_lowercase();
    if normalized.is_empty() || is_unknown_contributor_sentinel(&normalized) {
        return false;
    }
    matches!(
        normalized.as_str(),
        "n/a"
            | "na"
            | "tbd"
            | "tba"
            | "author"
            | "editor"
            | "translator"
            | "various"
            | "staff"
            | "none"
            | "-"
            | "—"
            | "placeholder"
            | "no author"
            | "unknown name"
    ) || normalized.starts_with("unknown ")
        || normalized.starts_with("name of ")
}

/// Validate one dataset with the default (governed) policy.
pub fn validate_dataset(dataset: &Dataset) -> Vec<Finding> {
    validate_dataset_with(dataset, &ValidationOptions::default())
}

/// Validate one dataset with explicit policy.
pub fn validate_dataset_with(dataset: &Dataset, options: &ValidationOptions) -> Vec<Finding> {
    let mut findings = Vec::new();
    validate_dataset_inner(dataset, None, options, &mut findings);
    sort_findings(&mut findings);
    findings
}

/// Validate several datasets and detect cross-dataset collisions.
pub fn validate_datasets(datasets: &[Dataset]) -> Vec<Finding> {
    validate_datasets_with(datasets, &ValidationOptions::default())
}

/// Validate several datasets with explicit policy.
pub fn validate_datasets_with(datasets: &[Dataset], options: &ValidationOptions) -> Vec<Finding> {
    let mut findings = Vec::new();
    for (index, dataset) in datasets.iter().enumerate() {
        validate_dataset_inner(dataset, Some(index), options, &mut findings);
    }

    let mut providers: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (index, dataset) in datasets.iter().enumerate() {
        let provider = clean_text(&dataset.provider);
        if !provider.is_empty() {
            providers.entry(provider).or_default().push(index);
        }
    }
    for (provider, indexes) in providers {
        if indexes.len() <= 1 {
            continue;
        }
        for index in indexes {
            push(
                &mut findings,
                FindingCode::DatasetDuplicateProvider,
                dataset_path(Some(index), "provider"),
                format!("provider {provider} is declared by more than one dataset"),
            );
        }
    }

    // Cross-dataset ISBN collisions are the only identity collisions that can
    // span providers; provider-scoped product identities cannot.
    let mut isbns: BTreeMap<String, Vec<(usize, usize)>> = BTreeMap::new();
    for (dataset_index, dataset) in datasets.iter().enumerate() {
        for (record_index, record) in dataset.records.iter().enumerate() {
            if let Some(isbn) = normalize_isbn13(record.edition_isbn()) {
                isbns
                    .entry(isbn)
                    .or_default()
                    .push((dataset_index, record_index));
            }
        }
    }
    for (isbn, rows) in isbns {
        let dataset_count = rows
            .iter()
            .map(|(dataset_index, _)| *dataset_index)
            .collect::<BTreeSet<_>>()
            .len();
        if dataset_count <= 1 {
            continue;
        }
        for (dataset_index, record_index) in rows {
            push(
                &mut findings,
                FindingCode::RecordDuplicateIsbn,
                record_path(Some(dataset_index), record_index, "edition.isbn_13"),
                format!("isbn_13 {isbn} is declared by more than one dataset"),
            );
        }
    }

    sort_findings(&mut findings);
    findings
}

/// Load and validate every dataset in a directory.
pub fn validate_dir(dir: impl AsRef<Path>) -> anyhow::Result<Vec<Finding>> {
    let datasets = crate::record::load_dir(dir)?
        .into_iter()
        .map(|loaded| loaded.dataset)
        .collect::<Vec<_>>();
    Ok(validate_datasets(&datasets))
}

/// Load and validate every dataset in a directory with explicit policy.
pub fn validate_dir_with(
    dir: impl AsRef<Path>,
    options: &ValidationOptions,
) -> anyhow::Result<Vec<Finding>> {
    let datasets = crate::record::load_dir(dir)?
        .into_iter()
        .map(|loaded| loaded.dataset)
        .collect::<Vec<_>>();
    Ok(validate_datasets_with(&datasets, options))
}

/// Build the informational coverage report for one dataset.
pub fn coverage_report(dataset: &Dataset) -> CoverageReport {
    let mut report = CoverageReport {
        provider: clean_text(&dataset.provider),
        records: dataset.records.len(),
        ..CoverageReport::default()
    };
    let mut identities: BTreeMap<String, usize> = BTreeMap::new();

    for record in &dataset.records {
        if normalize_isbn13(record.edition_isbn()).is_none() {
            let reason = record
                .missing_fields
                .get("isbn_13")
                .is_some_and(|reason| !reason.trim().is_empty());
            if reason {
                report.missing_isbn_with_reason += 1;
            } else {
                report.missing_isbn_without_reason += 1;
            }
        }
        if normalize_iso_date(record.edition_published_on()).is_none() {
            report.missing_published_on += 1;
        }
        let cover_source = record
            .cover
            .as_ref()
            .and_then(|cover| clean_optional(cover.source_url.as_deref()));
        if cover_source.is_none() {
            let has_reason = clean_optional(record.no_cover_reason.as_deref()).is_some()
                || clean_optional(record.cover_fallback_reason.as_deref()).is_some();
            if has_reason {
                report.missing_cover_with_reason += 1;
            } else {
                report.missing_cover_without_reason += 1;
            }
        }
        if clean_optional(record.storefront_url.as_deref()).is_none() {
            report.missing_storefront_url += 1;
        }
        if record.review_links.is_empty() {
            report.missing_review_links += 1;
        }
        if !record.missing_fields.is_empty() {
            report.structured_missing_fields += 1;
        }
        if record
            .contributors
            .iter()
            .any(|contributor| is_unknown_contributor_sentinel(&contributor.name))
        {
            report.unknown_contributor += 1;
        }
        let identity = select_identity(&dataset.provider, record);
        if identity.kind != IdentityKind::Unknown {
            *identities.entry(identity.key).or_insert(0) += 1;
        }
    }
    report.duplicate_source_identities = identities.values().filter(|count| **count > 1).sum();
    report
}

fn validate_dataset_inner(
    dataset: &Dataset,
    dataset_index: Option<usize>,
    options: &ValidationOptions,
    findings: &mut Vec<Finding>,
) {
    let provider = clean_text(&dataset.provider);
    if provider.is_empty() {
        push(
            findings,
            FindingCode::DatasetProviderRequired,
            dataset_path(dataset_index, "provider"),
            "provider is required",
        );
    } else if !valid_provider_slug(&provider) {
        push(
            findings,
            FindingCode::DatasetProviderInvalid,
            dataset_path(dataset_index, "provider"),
            "provider must be a lowercase slug using letters, digits, '-' or '_'",
        );
    }
    match dataset.retrieved_at.as_deref().map(str::trim) {
        None | Some("") => push(
            findings,
            FindingCode::DatasetRetrievedAtRequired,
            dataset_path(dataset_index, "retrieved_at"),
            "retrieved_at is required",
        ),
        Some(value) if OffsetDateTime::parse(value, &Rfc3339).is_err() => push(
            findings,
            FindingCode::DatasetRetrievedAtInvalid,
            dataset_path(dataset_index, "retrieved_at"),
            "retrieved_at must be an RFC 3339 timestamp",
        ),
        _ => {}
    }
    if clean_optional(dataset.license_note.as_deref()).is_none() {
        push(
            findings,
            FindingCode::DatasetLicenseNoteRequired,
            dataset_path(dataset_index, "license_note"),
            "license_note is required",
        );
    }
    if dataset.records.is_empty() {
        push(
            findings,
            FindingCode::DatasetRecordsEmpty,
            dataset_path(dataset_index, "records"),
            "dataset has no records",
        );
    }
    match dataset.provider_permissions.as_ref() {
        Some(permissions) => validate_permissions(&provider, permissions, dataset_index, findings),
        None => push(
            findings,
            FindingCode::DatasetProviderPermissionsRequired,
            dataset_path(dataset_index, "provider_permissions"),
            "provider_permissions is required",
        ),
    }
    if let Some(expected) = options.expected_record_count
        && dataset.records.len() < expected
    {
        push(
            findings,
            FindingCode::DatasetRecordCountBelowExpected,
            dataset_path(dataset_index, "records"),
            format!(
                "dataset has {} records, below the expected floor of {expected}",
                dataset.records.len()
            ),
        );
    }

    for (record_index, record) in dataset.records.iter().enumerate() {
        validate_record(
            &provider,
            dataset.provider_permissions.as_ref(),
            record,
            dataset_index,
            record_index,
            options,
            findings,
        );
    }
    validate_dataset_duplicates(&provider, dataset, dataset_index, findings);
}

fn validate_permissions(
    provider: &str,
    permissions: &ProviderPermissions,
    dataset_index: Option<usize>,
    findings: &mut Vec<Finding>,
) {
    let declared_provider = clean_text(&permissions.provider);
    if declared_provider.is_empty() {
        push(
            findings,
            FindingCode::PermissionsProviderRequired,
            dataset_path(dataset_index, "provider_permissions.provider"),
            "provider_permissions.provider is required",
        );
    } else if declared_provider != provider {
        push(
            findings,
            FindingCode::PermissionsProviderMismatch,
            dataset_path(dataset_index, "provider_permissions.provider"),
            "provider_permissions.provider must match the dataset provider",
        );
    }

    if permissions.source_urls.is_empty() {
        push(
            findings,
            FindingCode::PermissionsSourceUrlsRequired,
            dataset_path(dataset_index, "provider_permissions.source_urls"),
            "at least one permission source URL is required",
        );
    }
    for (index, url) in permissions.source_urls.iter().enumerate() {
        let path = dataset_path(
            dataset_index,
            &format!("provider_permissions.source_urls[{index}]"),
        );
        match parse_https(url) {
            Err(error) => push(
                findings,
                FindingCode::PermissionsSourceUriInvalid,
                path.clone(),
                url_error_message(error),
            ),
            Ok(parsed) => {
                if !host_is_allowed(&parsed.host, &permissions.source_hosts) {
                    push(
                        findings,
                        FindingCode::PermissionsSourceUriHostNotAllowed,
                        path.clone(),
                        "permission source URL host must be listed in provider_permissions.source_hosts",
                    );
                }
                if is_private_host(&parsed.host) {
                    push(
                        findings,
                        FindingCode::PermissionsSourceUriPrivateHost,
                        path,
                        "permission source URL host must not be private, loopback, or link-local",
                    );
                }
            }
        }
    }

    if permissions.source_hosts.is_empty() {
        push(
            findings,
            FindingCode::PermissionsSourceHostsRequired,
            dataset_path(dataset_index, "provider_permissions.source_hosts"),
            "at least one permission source host is required",
        );
    }
    for (index, host) in permissions.source_hosts.iter().enumerate() {
        let path = dataset_path(
            dataset_index,
            &format!("provider_permissions.source_hosts[{index}]"),
        );
        match normalize_host(host) {
            Some(normalized) if is_private_host(&normalized) => push(
                findings,
                FindingCode::PermissionsSourceHostPrivate,
                path,
                "permission source host must not be private, loopback, or link-local",
            ),
            Some(_) => {}
            None => push(
                findings,
                FindingCode::PermissionsSourceHostInvalid,
                path,
                "permission source host must be a bare lowercase hostname",
            ),
        }
    }

    match permissions.cover_cache_policy.as_deref() {
        None => push(
            findings,
            FindingCode::PermissionsCoverCachePolicyRequired,
            dataset_path(dataset_index, "provider_permissions.cover_cache_policy"),
            "cover_cache_policy is required",
        ),
        Some(policy) if !valid_cover_policy(policy) => push(
            findings,
            FindingCode::PermissionsCoverCachePolicyUnsupported,
            dataset_path(dataset_index, "provider_permissions.cover_cache_policy"),
            "cover_cache_policy must be cache_allowed, no_covers_sourced, or link_only",
        ),
        Some("no_covers_sourced") if !permissions.cover_hosts.is_empty() => push(
            findings,
            FindingCode::PermissionsCoverHostsNotAllowed,
            dataset_path(dataset_index, "provider_permissions.cover_hosts"),
            "cover_hosts must be empty when cover_cache_policy is no_covers_sourced",
        ),
        _ => {}
    }
    if permissions.cover_cache_policy.as_deref() != Some("no_covers_sourced")
        && permissions.cover_hosts.is_empty()
    {
        push(
            findings,
            FindingCode::PermissionsCoverHostsRequired,
            dataset_path(dataset_index, "provider_permissions.cover_hosts"),
            "at least one cover host is required when covers are cached",
        );
    }
    for (index, host) in permissions.cover_hosts.iter().enumerate() {
        let path = dataset_path(
            dataset_index,
            &format!("provider_permissions.cover_hosts[{index}]"),
        );
        match normalize_host(host) {
            Some(normalized) if is_private_host(&normalized) => push(
                findings,
                FindingCode::PermissionsCoverHostPrivate,
                path,
                "cover host must not be private, loopback, or link-local",
            ),
            Some(_) => {}
            None => push(
                findings,
                FindingCode::PermissionsCoverHostInvalid,
                path,
                "cover host must be a bare lowercase hostname",
            ),
        }
    }

    if clean_optional(permissions.permission_basis.as_deref()).is_none() {
        push(
            findings,
            FindingCode::PermissionsPermissionBasisRequired,
            dataset_path(dataset_index, "provider_permissions.permission_basis"),
            "permission_basis is required",
        );
    }
    if permissions.excluded_content.is_empty() {
        push(
            findings,
            FindingCode::PermissionsExcludedContentRequired,
            dataset_path(dataset_index, "provider_permissions.excluded_content"),
            "excluded_content must name at least one excluded content class",
        );
    }
    if clean_optional(permissions.takedown_contact.as_deref()).is_none() {
        push(
            findings,
            FindingCode::PermissionsTakedownContactRequired,
            dataset_path(dataset_index, "provider_permissions.takedown_contact"),
            "takedown_contact is required",
        );
    }
    match permissions.not_legal_advice.as_ref() {
        None => push(
            findings,
            FindingCode::PermissionsNotLegalAdviceRequired,
            dataset_path(dataset_index, "provider_permissions.not_legal_advice"),
            "not_legal_advice is required",
        ),
        Some(statement) if !statement.is_affirmed() => push(
            findings,
            FindingCode::PermissionsNotLegalAdviceInvalid,
            dataset_path(dataset_index, "provider_permissions.not_legal_advice"),
            "not_legal_advice must affirm the policy statement",
        ),
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn validate_record(
    dataset_provider: &str,
    permissions: Option<&ProviderPermissions>,
    record: &Record,
    dataset_index: Option<usize>,
    record_index: usize,
    options: &ValidationOptions,
    findings: &mut Vec<Finding>,
) {
    let path = |suffix: &str| record_path(dataset_index, record_index, suffix);
    let source_hosts = permissions
        .map(|permissions| permissions.source_hosts.as_slice())
        .unwrap_or(&[]);
    let cover_hosts = permissions
        .map(|permissions| permissions.cover_hosts.as_slice())
        .unwrap_or(&[]);

    match parse_https(&record.source_uri) {
        Err(crate::url::UrlError::Empty) => push(
            findings,
            FindingCode::RecordSourceUriRequired,
            path("source_uri"),
            "source_uri is required",
        ),
        Err(error) => push(
            findings,
            FindingCode::RecordSourceUriInvalid,
            path("source_uri"),
            url_error_message(error),
        ),
        Ok(parsed) => {
            if permissions.is_some() && !host_is_allowed(&parsed.host, source_hosts) {
                push(
                    findings,
                    FindingCode::RecordSourceUriHostNotAllowed,
                    path("source_uri"),
                    "source_uri host is not allowlisted for this provider",
                );
            }
            if is_private_host(&parsed.host) {
                push(
                    findings,
                    FindingCode::RecordSourceUriPrivateHost,
                    path("source_uri"),
                    "source_uri host must not be private, loopback, or link-local",
                );
            }
        }
    }

    if clean_optional(Some(record.source_product_id.as_str())).is_none() {
        push(
            findings,
            FindingCode::RecordSourceProductIdRequired,
            path("source_product_id"),
            "source_product_id is required",
        );
    }
    if let Some(declared_provider) = record.provider.as_deref()
        && clean_text(declared_provider) != dataset_provider
    {
        push(
            findings,
            FindingCode::RecordProviderMismatch,
            path("provider"),
            "record provider must match the dataset provider",
        );
    }
    if clean_optional(Some(record.publisher.as_str())).is_none() {
        push(
            findings,
            FindingCode::RecordPublisherRequired,
            path("publisher"),
            "publisher is required",
        );
    }

    match record.work.as_ref() {
        None => push(
            findings,
            FindingCode::RecordWorkRequired,
            path("work"),
            "work is required",
        ),
        Some(work) if clean_optional(Some(work.title.as_str())).is_none() => push(
            findings,
            FindingCode::RecordWorkTitleRequired,
            path("work.title"),
            "work title is required",
        ),
        Some(_) => {}
    }
    match record.edition.as_ref() {
        None => push(
            findings,
            FindingCode::RecordEditionRequired,
            path("edition"),
            "edition is required",
        ),
        Some(edition) => {
            if clean_optional(Some(edition.title.as_str())).is_none() {
                push(
                    findings,
                    FindingCode::RecordEditionTitleRequired,
                    path("edition.title"),
                    "edition title is required",
                );
            }
            if clean_optional(edition.format.as_deref()).is_none() {
                push(
                    findings,
                    FindingCode::RecordFormatRequired,
                    path("edition.format"),
                    "edition format is required",
                );
            } else if edition
                .format
                .as_deref()
                .and_then(crate::normalize::EditionFormat::parse)
                .is_none()
            {
                push(
                    findings,
                    FindingCode::RecordFormatUnsupported,
                    path("edition.format"),
                    "edition format must be paperback, hardcover, ebook, or audiobook",
                );
            }
            if let Some(published_on) = edition.published_on.as_deref()
                && clean_optional(Some(published_on)).is_some()
                && normalize_iso_date(Some(published_on)).is_none()
            {
                push(
                    findings,
                    FindingCode::RecordPublishedOnInvalid,
                    path("edition.published_on"),
                    "published_on must be an ISO date",
                );
            }
            if edition.page_count.is_some_and(|count| count < 1) {
                push(
                    findings,
                    FindingCode::RecordPageCountInvalid,
                    path("edition.page_count"),
                    "page_count must be a positive integer",
                );
            }
            if let Some(dimensions) = edition.dimensions.as_ref() {
                let invalid = [
                    dimensions.height_mm,
                    dimensions.width_mm,
                    dimensions.depth_mm,
                ]
                .into_iter()
                .flatten()
                .any(|value| value < 1);
                if invalid {
                    push(
                        findings,
                        FindingCode::RecordDimensionsInvalid,
                        path("edition.dimensions"),
                        "dimension values must be positive integers",
                    );
                }
            }
        }
    }

    match normalize_isbn13(record.edition_isbn()) {
        Some(_) => {}
        None => {
            let has_reason = record
                .edition_isbn()
                .is_some_and(|isbn| clean_optional(Some(isbn)).is_some());
            if has_reason {
                push(
                    findings,
                    FindingCode::RecordIsbnInvalid,
                    path("edition.isbn_13"),
                    "isbn_13 must have a valid ISBN-13 check digit",
                );
            } else if record
                .missing_fields
                .get("isbn_13")
                .is_none_or(|reason| reason.trim().is_empty())
            {
                push(
                    findings,
                    FindingCode::RecordIsbnMissingReason,
                    path("missing_fields.isbn_13"),
                    "a missing isbn_13 requires a missing_fields reason",
                );
            }
        }
    }

    if let Some(work) = record.work.as_ref()
        && work
            .original_language_code
            .as_deref()
            .is_some_and(|code| clean_optional(Some(code)).is_some() && !valid_language_code(code))
    {
        push(
            findings,
            FindingCode::RecordLanguageCodeInvalid,
            path("work.original_language_code"),
            "original_language_code must be a three-letter lowercase code",
        );
    }
    if let Some(edition) = record.edition.as_ref()
        && edition
            .language_code
            .as_deref()
            .is_some_and(|code| clean_optional(Some(code)).is_some() && !valid_language_code(code))
    {
        push(
            findings,
            FindingCode::RecordLanguageCodeInvalid,
            path("edition.language_code"),
            "language_code must be a three-letter lowercase code",
        );
    }

    if record.contributors.is_empty() {
        push(
            findings,
            FindingCode::RecordContributorsRequired,
            path("contributors"),
            "at least one contributor is required",
        );
    }
    for (index, contributor) in record.contributors.iter().enumerate() {
        let name = clean_text(&contributor.name);
        if name.is_empty() {
            push(
                findings,
                FindingCode::RecordContributorNameRequired,
                path(&format!("contributors[{index}].name")),
                "contributor name is required",
            );
        } else {
            let sentinel = is_unknown_contributor_sentinel(&name);
            if is_placeholder_contributor(&name)
                || (sentinel && !options.allow_unknown_contributor_sentinel)
            {
                push(
                    findings,
                    FindingCode::RecordContributorPlaceholder,
                    path(&format!("contributors[{index}].name")),
                    "contributor name is a placeholder, not a sourced name",
                );
            }
        }
        if clean_optional(Some(contributor.role.as_str())).is_none() {
            push(
                findings,
                FindingCode::RecordContributorRoleRequired,
                path(&format!("contributors[{index}].role")),
                "contributor role is required",
            );
        }
    }

    if record.displayed_fields.is_empty() {
        push(
            findings,
            FindingCode::RecordDisplayedFieldsRequired,
            path("displayed_fields"),
            "displayed_fields must not be empty",
        );
    }
    for (index, field) in record.displayed_fields.iter().enumerate() {
        let field = clean_text(field).to_lowercase();
        if !ALLOWED_DISPLAYED_FIELDS.contains(&field.as_str()) {
            push(
                findings,
                FindingCode::RecordDisplayedFieldUnsupported,
                path(&format!("displayed_fields[{index}]")),
                "displayed field is not factual catalog metadata",
            );
            continue;
        }
        if !displayed_field_value(record, &field) {
            push(
                findings,
                FindingCode::RecordDisplayedFieldValueMissing,
                path(&format!("displayed_fields[{index}]")),
                "displayed field value is missing",
            );
        }
        if !record.field_sources.contains_key(&field) {
            push(
                findings,
                FindingCode::RecordDisplayedFieldSourceMissing,
                path(&format!("displayed_fields[{index}]")),
                "displayed field requires field_sources provenance",
            );
        }
    }
    for field in RICH_METADATA_FIELDS {
        if rich_metadata_present(record, field) && !record.field_sources.contains_key(field) {
            push(
                findings,
                FindingCode::RecordRichMetadataSourceMissing,
                path(&format!("field_sources.{field}")),
                "rich metadata field requires field_sources provenance",
            );
        }
    }

    if record.field_sources.is_empty() {
        push(
            findings,
            FindingCode::RecordFieldSourcesRequired,
            path("field_sources"),
            "field_sources provenance is required",
        );
    }
    for (field, source) in &record.field_sources {
        validate_field_source(
            dataset_provider,
            record,
            source,
            &path(&format!("field_sources.{field}")),
            findings,
        );
    }

    match record.curation.as_ref() {
        None => push(
            findings,
            FindingCode::RecordCurationRequired,
            path("curation"),
            "curation status is required",
        ),
        Some(curation) if clean_text(&curation.status) != "approved" => push(
            findings,
            FindingCode::RecordCurationNotApproved,
            path("curation.status"),
            "curation status must be approved",
        ),
        Some(_) => {}
    }

    if record
        .source_sku
        .as_deref()
        .is_some_and(|sku| sku.to_lowercase().contains("supporter"))
    {
        push(
            findings,
            FindingCode::RecordSourceSkuUnsupported,
            path("source_sku"),
            "supporter-only SKUs are not allowed",
        );
    }
    if let Some(slug_scope) = record.slug_scope.as_deref()
        && !valid_scope(clean_text(slug_scope).as_str())
    {
        push(
            findings,
            FindingCode::RecordSlugScopeInvalid,
            path("slug_scope"),
            "slug_scope must be a lowercase hyphenated slug",
        );
    }

    validate_cover(
        dataset_provider,
        record,
        cover_hosts,
        permissions.is_some(),
        &path,
        findings,
    );
    validate_record_urls(record, source_hosts, permissions.is_some(), &path, findings);
    validate_series(record, source_hosts, permissions.is_some(), &path, findings);
}

fn validate_field_source(
    dataset_provider: &str,
    record: &Record,
    source: &FieldSource,
    path: &str,
    findings: &mut Vec<Finding>,
) {
    let base = path.to_string();
    if clean_text(&source.provider) != dataset_provider {
        push(
            findings,
            FindingCode::RecordFieldSourceProviderMismatch,
            base.clone(),
            "field_sources provider must match the dataset provider",
        );
    }
    if clean_text(&source.source_uri) != clean_text(&record.source_uri) {
        push(
            findings,
            FindingCode::RecordFieldSourceUriMismatch,
            base.clone(),
            "field_sources source_uri must match the record source_uri",
        );
    }
    if !APPROVED_FIELD_SOURCE_TYPES.contains(&source.source_type.as_str()) {
        push(
            findings,
            FindingCode::RecordFieldSourceTypeInvalid,
            base.clone(),
            "field_sources source_type must be publisher_dataset or publisher_official_page",
        );
    }
    if clean_optional(Some(source.rights_basis.as_str())).is_none() {
        push(
            findings,
            FindingCode::RecordFieldSourceRightsBasisRequired,
            base,
            "field_sources rights_basis is required",
        );
    }
}

fn validate_cover(
    dataset_provider: &str,
    record: &Record,
    cover_hosts: &[String],
    has_permissions: bool,
    path: &impl Fn(&str) -> String,
    findings: &mut Vec<Finding>,
) {
    let cover_source = record
        .cover
        .as_ref()
        .and_then(|cover| clean_optional(cover.source_url.as_deref()));
    let Some(cover) = record.cover.as_ref() else {
        require_cover_reason(record, path, findings);
        return;
    };
    let Some(source_url) = cover_source else {
        require_cover_reason(record, path, findings);
        return;
    };

    match parse_https_host(&source_url) {
        Err(error) => push(
            findings,
            FindingCode::RecordCoverUrlInvalid,
            path("cover.source_url"),
            url_error_message(error),
        ),
        Ok(parsed) => {
            if has_permissions && !host_is_allowed(&parsed.host, cover_hosts) {
                push(
                    findings,
                    FindingCode::RecordCoverHostNotAllowed,
                    path("cover.source_url"),
                    "cover source_url host is not allowlisted for this provider",
                );
            }
            if is_private_host(&parsed.host) {
                push(
                    findings,
                    FindingCode::RecordCoverHostPrivate,
                    path("cover.source_url"),
                    "cover source_url host must not be private, loopback, or link-local",
                );
            }
        }
    }
    if clean_optional(cover.provider.as_deref()).as_deref() != Some(dataset_provider) {
        push(
            findings,
            FindingCode::RecordCoverProviderInvalid,
            path("cover.provider"),
            "cover provider is required and must match the dataset provider",
        );
    }
    let rights_basis = clean_optional(cover.rights_basis.as_deref());
    if rights_basis.is_none() {
        push(
            findings,
            FindingCode::RecordCoverRightsBasisRequired,
            path("cover.rights_basis"),
            "cover rights_basis is required",
        );
    }
    if clean_optional(cover.cache_policy.as_deref()).as_deref() != Some("cache_allowed") {
        push(
            findings,
            FindingCode::RecordCoverCachePolicyInvalid,
            path("cover.cache_policy"),
            "cover cache_policy must be cache_allowed",
        );
    } else if rights_basis
        .as_deref()
        .is_some_and(|rights| rights != "local_cache_permitted")
    {
        push(
            findings,
            FindingCode::RecordCoverRightsBasisInvalid,
            path("cover.rights_basis"),
            "cached cover requires local_cache_permitted rights",
        );
    }
}

fn require_cover_reason(
    record: &Record,
    path: &impl Fn(&str) -> String,
    findings: &mut Vec<Finding>,
) {
    let has_reason = clean_optional(record.no_cover_reason.as_deref()).is_some()
        || clean_optional(record.cover_fallback_reason.as_deref()).is_some();
    if !has_reason {
        push(
            findings,
            FindingCode::RecordCoverReasonRequired,
            path("cover"),
            "cover source_url or no_cover_reason is required",
        );
    }
}

fn validate_record_urls(
    record: &Record,
    source_hosts: &[String],
    has_permissions: bool,
    path: &impl Fn(&str) -> String,
    findings: &mut Vec<Finding>,
) {
    if let Some(storefront_url) = record.storefront_url.as_deref()
        && clean_optional(Some(storefront_url)).is_some()
    {
        validate_url_field(
            "storefront_url",
            storefront_url,
            source_hosts,
            has_permissions,
            path,
            findings,
            false,
        );
    }
    for (index, praise) in record.editorial_praise.iter().enumerate() {
        if let Some(source_uri) = praise.source_uri.as_deref()
            && clean_optional(Some(source_uri)).is_some()
        {
            validate_url_field(
                &format!("editorial_praise[{index}].source_uri"),
                source_uri,
                source_hosts,
                has_permissions,
                path,
                findings,
                false,
            );
        }
    }
    for (index, review) in record.review_links.iter().enumerate() {
        if let Some(source_uri) = review.source_uri.as_deref()
            && clean_optional(Some(source_uri)).is_some()
        {
            validate_url_field(
                &format!("review_links[{index}].source_uri"),
                source_uri,
                source_hosts,
                has_permissions,
                path,
                findings,
                false,
            );
        }
    }
    if let Some(cover) = record.cover.as_ref()
        && let Some(attribution_url) = cover.attribution_url.as_deref()
        && clean_optional(Some(attribution_url)).is_some()
    {
        validate_url_field(
            "cover.attribution_url",
            attribution_url,
            source_hosts,
            has_permissions,
            path,
            findings,
            true,
        );
    }
}

fn validate_series(
    record: &Record,
    source_hosts: &[String],
    has_permissions: bool,
    path: &impl Fn(&str) -> String,
    findings: &mut Vec<Finding>,
) {
    for (index, membership) in record.series.iter().enumerate() {
        if clean_optional(Some(membership.title.as_str())).is_none() {
            push(
                findings,
                FindingCode::RecordSeriesTitleRequired,
                path(&format!("series[{index}].title")),
                "series title is required",
            );
        }
        let membership_slug = membership.slug.as_deref().map(clean_text);
        match membership_slug.as_deref() {
            None => push(
                findings,
                FindingCode::RecordSeriesSlugRequired,
                path(&format!("series[{index}].slug")),
                "series slug is required",
            ),
            Some("") => push(
                findings,
                FindingCode::RecordSeriesSlugRequired,
                path(&format!("series[{index}].slug")),
                "series slug is required",
            ),
            Some(slug) if !valid_scope(slug) => push(
                findings,
                FindingCode::RecordSeriesSlugInvalid,
                path(&format!("series[{index}].slug")),
                "series slug must be a lowercase hyphenated slug",
            ),
            Some(_) => {}
        }
        if membership.position.is_some_and(|position| position < 1) {
            push(
                findings,
                FindingCode::RecordSeriesPositionInvalid,
                path(&format!("series[{index}].position")),
                "series position must be a positive integer",
            );
        }
        if let Some(source_uri) = membership.source_uri.as_deref()
            && clean_optional(Some(source_uri)).is_some()
        {
            validate_url_field(
                &format!("series[{index}].source_uri"),
                source_uri,
                source_hosts,
                has_permissions,
                path,
                findings,
                false,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn validate_url_field(
    suffix: &str,
    url: &str,
    allowed_hosts: &[String],
    has_permissions: bool,
    path: &impl Fn(&str) -> String,
    findings: &mut Vec<Finding>,
    relaxed_path: bool,
) {
    let parsed = if relaxed_path {
        parse_https_host(url)
    } else {
        parse_https(url)
    };
    match parsed {
        Err(error) => push(
            findings,
            FindingCode::RecordUrlInvalid,
            path(suffix),
            url_error_message(error),
        ),
        Ok(parsed) => {
            if has_permissions && !host_is_allowed(&parsed.host, allowed_hosts) {
                push(
                    findings,
                    FindingCode::RecordUrlHostNotAllowed,
                    path(suffix),
                    "URL host is not allowlisted for this provider",
                );
            }
            if is_private_host(&parsed.host) {
                push(
                    findings,
                    FindingCode::RecordUrlPrivateHost,
                    path(suffix),
                    "URL host must not be private, loopback, or link-local",
                );
            }
        }
    }
}

fn validate_dataset_duplicates(
    provider: &str,
    dataset: &Dataset,
    dataset_index: Option<usize>,
    findings: &mut Vec<Finding>,
) {
    let mut identities: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut isbns: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut slugs: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (index, record) in dataset.records.iter().enumerate() {
        let identity = select_identity(provider, record);
        if identity.kind != IdentityKind::Unknown {
            identities.entry(identity.key).or_default().push(index);
        }
        if let Some(isbn) = normalize_isbn13(record.edition_isbn()) {
            isbns.entry(isbn).or_default().push(index);
        }
        let slug = edition_slug(record);
        if !slug.is_empty() {
            slugs.entry(slug).or_default().push(index);
        }
    }
    for (identity, rows) in identities {
        if rows.len() <= 1 {
            continue;
        }
        for index in rows {
            push(
                findings,
                FindingCode::RecordDuplicateSourceIdentity,
                record_path(dataset_index, index, "identity"),
                format!("duplicate source identity {identity}"),
            );
        }
    }
    for (isbn, rows) in isbns {
        if rows.len() <= 1 {
            continue;
        }
        for index in rows {
            push(
                findings,
                FindingCode::RecordDuplicateIsbn,
                record_path(dataset_index, index, "edition.isbn_13"),
                format!("duplicate isbn_13 {isbn}"),
            );
        }
    }
    for (slug, rows) in slugs {
        if rows.len() <= 1 {
            continue;
        }
        for index in rows {
            push(
                findings,
                FindingCode::RecordDuplicateEditionSlug,
                record_path(dataset_index, index, "edition_slug"),
                format!("duplicate edition slug {slug}"),
            );
        }
    }
}

fn displayed_field_value(record: &Record, field: &str) -> bool {
    let work = record.work.as_ref();
    let edition = record.edition.as_ref();
    match field {
        "title" | "subtitle" | "format" | "published_on" | "isbn_13" => {
            edition
                .map(|edition| match field {
                    "title" => nonblank(&edition.title),
                    "subtitle" => nonblank_opt(edition.subtitle.as_deref()),
                    "format" => nonblank_opt(edition.format.as_deref()),
                    "published_on" => nonblank_opt(edition.published_on.as_deref()),
                    "isbn_13" => nonblank_opt(edition.isbn_13.as_deref()),
                    _ => false,
                })
                .unwrap_or(false)
                || work
                    .map(|work| match field {
                        "title" => nonblank(&work.title),
                        "subtitle" => nonblank_opt(work.subtitle.as_deref()),
                        _ => false,
                    })
                    .unwrap_or(false)
        }
        "source_url" => record
            .cover
            .as_ref()
            .is_some_and(|cover| nonblank_opt(cover.source_url.as_deref())),
        "description" => nonblank_opt(record.description.as_deref()),
        "synopsis" => nonblank_opt(record.synopsis.as_deref()),
        "storefront_url" => {
            nonblank_opt(record.storefront_url.as_deref()) || nonblank(&record.source_uri)
        }
        "editorial_praise" => !record.editorial_praise.is_empty(),
        "review_links" => !record.review_links.is_empty(),
        "contributors" => !record.contributors.is_empty(),
        "publisher" => nonblank(&record.publisher),
        "imprint" => nonblank_opt(record.imprint.as_deref()),
        "cover" => record.cover.is_some(),
        "original_title" => work.is_some_and(|work| nonblank_opt(work.original_title.as_deref())),
        "original_language_code" => {
            work.is_some_and(|work| nonblank_opt(work.original_language_code.as_deref()))
        }
        "subjects" => work.is_some_and(|work| !work.subjects.is_empty()),
        "language_code" => {
            edition.is_some_and(|edition| nonblank_opt(edition.language_code.as_deref()))
        }
        "page_count" => edition.is_some_and(|edition| edition.page_count.is_some()),
        "dimensions" => edition.is_some_and(|edition| edition.dimensions.is_some()),
        _ => false,
    }
}

fn rich_metadata_present(record: &Record, field: &str) -> bool {
    let work = record.work.as_ref();
    let edition = record.edition.as_ref();
    match field {
        "original_title" => work.is_some_and(|work| nonblank_opt(work.original_title.as_deref())),
        "original_language_code" => {
            work.is_some_and(|work| nonblank_opt(work.original_language_code.as_deref()))
        }
        "subjects" => work.is_some_and(|work| !work.subjects.is_empty()),
        "language_code" => {
            edition.is_some_and(|edition| nonblank_opt(edition.language_code.as_deref()))
        }
        "page_count" => edition.is_some_and(|edition| edition.page_count.is_some()),
        "dimensions" => edition.is_some_and(|edition| edition.dimensions.is_some()),
        _ => false,
    }
}

fn valid_language_code(value: &str) -> bool {
    let value = value.trim();
    value.len() == 3 && value.bytes().all(|byte| byte.is_ascii_lowercase())
}

fn valid_scope(value: &str) -> bool {
    let mut chars = value.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_lowercase()
        && chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-')
}

fn valid_provider_slug(provider: &str) -> bool {
    let mut chars = provider.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_alphanumeric()
        && chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
}

fn valid_cover_policy(policy: &str) -> bool {
    matches!(
        clean_text(policy).as_str(),
        "cache_allowed" | "no_covers_sourced" | "link_only"
    )
}

fn url_error_message(error: crate::url::UrlError) -> &'static str {
    match error {
        crate::url::UrlError::Empty => "URL is required",
        crate::url::UrlError::NotHttps => "URL must use HTTPS",
        crate::url::UrlError::UserInfo => "URL must not include userinfo",
        crate::url::UrlError::MissingHost => "URL must include a host",
        crate::url::UrlError::InvalidHost => "URL host is invalid",
        crate::url::UrlError::UnsafePath => {
            "URL path must not contain dot segments, backslashes, or escapes"
        }
    }
}

fn dataset_path(index: Option<usize>, suffix: &str) -> String {
    match index {
        Some(index) => format!("datasets[{index}].{suffix}"),
        None => format!("dataset.{suffix}"),
    }
}

fn record_path(index: Option<usize>, record: usize, suffix: &str) -> String {
    match index {
        Some(index) => format!("datasets[{index}].records[{record}].{suffix}"),
        None => format!("records[{record}].{suffix}"),
    }
}

fn push(findings: &mut Vec<Finding>, code: FindingCode, path: String, message: impl Into<String>) {
    findings.push(Finding {
        code,
        path,
        message: message.into(),
    });
}

fn sort_findings(findings: &mut [Finding]) {
    findings.sort_by(|left, right| {
        (
            left.path.as_str(),
            left.code.as_str(),
            left.message.as_str(),
        )
            .cmp(&(
                right.path.as_str(),
                right.code.as_str(),
                right.message.as_str(),
            ))
    });
}

fn nonblank(value: &str) -> bool {
    !value.trim().is_empty()
}

fn nonblank_opt(value: Option<&str>) -> bool {
    value.is_some_and(nonblank)
}

#[cfg(test)]
mod tests {
    use super::{
        FindingCode, ValidationOptions, coverage_report, validate_dataset, validate_dataset_with,
        validate_datasets,
    };
    use crate::record::Dataset;
    use serde_json::{Value, json};

    fn base_dataset() -> Value {
        json!({
          "provider": "test_press",
          "retrieved_at": "2026-10-31T19:16:03Z",
          "license_note": "fixture license",
          "provider_permissions": {
            "provider": "test_press",
            "source_urls": ["https://example.test/books"],
            "source_hosts": ["example.test"],
            "cover_hosts": ["cdn.example.test"],
            "permission_basis": "Operator-authorized public catalog refresh.",
            "cover_cache_policy": "cache_allowed",
            "excluded_content": ["raw_html"],
            "takedown_contact": "https://example.test/contact",
            "not_legal_advice": "Not legal advice."
          },
          "records": [{
            "source_uri": "https://example.test/book/one",
            "source_product_id": "one",
            "publisher": "Test Press",
            "work": {"title": "The Employees", "publication_state": "published"},
            "edition": {
              "title": "The Employees",
              "format": "paperback",
              "published_on": "2021-05-11",
              "isbn_13": "978-1-56689-608-5"
            },
            "contributors": [{"name": "Olga Ravn", "role": "author"}],
            "cover": {
              "source_url": "https://cdn.example.test/cover.jpg",
              "provider": "test_press",
              "rights_basis": "local_cache_permitted",
              "cache_policy": "cache_allowed"
            },
            "displayed_fields": ["title", "contributors", "publisher", "format", "published_on", "isbn_13"],
            "field_sources": {
              "title": {"provider": "test_press", "source_uri": "https://example.test/book/one", "source_type": "publisher_dataset", "rights_basis": "fixture"},
              "contributors": {"provider": "test_press", "source_uri": "https://example.test/book/one", "source_type": "publisher_dataset", "rights_basis": "fixture"},
              "publisher": {"provider": "test_press", "source_uri": "https://example.test/book/one", "source_type": "publisher_dataset", "rights_basis": "fixture"},
              "format": {"provider": "test_press", "source_uri": "https://example.test/book/one", "source_type": "publisher_dataset", "rights_basis": "fixture"},
              "published_on": {"provider": "test_press", "source_uri": "https://example.test/book/one", "source_type": "publisher_dataset", "rights_basis": "fixture"},
              "isbn_13": {"provider": "test_press", "source_uri": "https://example.test/book/one", "source_type": "publisher_dataset", "rights_basis": "fixture"}
            },
            "curation": {"status": "approved", "notes": "fixture"}
          }]
        })
    }

    fn dataset(value: Value) -> Dataset {
        serde_json::from_value(value).expect("fixture dataset parses")
    }

    fn codes(findings: &[super::Finding]) -> Vec<FindingCode> {
        findings.iter().map(|finding| finding.code).collect()
    }

    #[test]
    fn valid_dataset_passes() {
        assert_eq!(validate_dataset(&dataset(base_dataset())), Vec::new());
    }

    #[test]
    fn reports_missing_and_invalid_record_fields() {
        let mut value = base_dataset();
        value["records"][0]["source_uri"] = json!("http://example.test/book");
        value["records"][0]["source_product_id"] = json!("");
        value["records"][0]["publisher"] = json!("");
        value["records"][0]["work"]["title"] = json!("");
        value["records"][0]["edition"]["title"] = json!("");
        value["records"][0]["edition"]["format"] = json!("bundle");
        value["records"][0]["edition"]["isbn_13"] = json!("978-1-56689-608-4");
        value["records"][0]["edition"]["published_on"] = json!("2021-02-30");
        value["records"][0]["contributors"] = json!([{"name": "N/A", "role": ""}]);
        value["records"][0]["cover"] = json!(null);
        value["records"][0]["no_cover_reason"] = json!(null);
        value["records"][0]["displayed_fields"] = json!([]);
        value["records"][0]["curation"] = json!(null);
        value["records"][0]["field_sources"] = json!({});
        let findings = validate_dataset(&dataset(value));
        let codes = codes(&findings);
        for expected in [
            FindingCode::RecordSourceUriInvalid,
            FindingCode::RecordSourceProductIdRequired,
            FindingCode::RecordPublisherRequired,
            FindingCode::RecordWorkTitleRequired,
            FindingCode::RecordEditionTitleRequired,
            FindingCode::RecordFormatUnsupported,
            FindingCode::RecordIsbnInvalid,
            FindingCode::RecordPublishedOnInvalid,
            FindingCode::RecordContributorPlaceholder,
            FindingCode::RecordContributorRoleRequired,
            FindingCode::RecordCoverReasonRequired,
            FindingCode::RecordDisplayedFieldsRequired,
            FindingCode::RecordCurationRequired,
            FindingCode::RecordFieldSourcesRequired,
        ] {
            assert!(
                codes.contains(&expected),
                "missing {expected}: {findings:#?}"
            );
        }
    }

    #[test]
    fn reports_permissions_and_dataset_findings() {
        let mut value = base_dataset();
        value["provider"] = json!("Bad Provider");
        value["retrieved_at"] = json!("not-a-timestamp");
        value["license_note"] = json!("");
        value["records"] = json!([]);
        value["provider_permissions"] = json!({
          "provider": "other_press",
          "source_urls": ["http://example.test/books"],
          "source_hosts": [],
          "cover_hosts": [],
          "cover_cache_policy": "sometimes",
          "excluded_content": [],
          "not_legal_advice": false
        });
        let findings = validate_dataset(&dataset(value));
        let codes = codes(&findings);
        for expected in [
            FindingCode::DatasetProviderInvalid,
            FindingCode::DatasetRetrievedAtInvalid,
            FindingCode::DatasetLicenseNoteRequired,
            FindingCode::DatasetRecordsEmpty,
            FindingCode::PermissionsProviderMismatch,
            FindingCode::PermissionsSourceUriInvalid,
            FindingCode::PermissionsSourceHostsRequired,
            FindingCode::PermissionsCoverHostsRequired,
            FindingCode::PermissionsCoverCachePolicyUnsupported,
            FindingCode::PermissionsPermissionBasisRequired,
            FindingCode::PermissionsTakedownContactRequired,
            FindingCode::PermissionsExcludedContentRequired,
            FindingCode::PermissionsNotLegalAdviceInvalid,
        ] {
            assert!(
                codes.contains(&expected),
                "missing {expected}: {findings:#?}"
            );
        }
    }

    #[test]
    fn detects_duplicates_and_provider_collisions() {
        let mut first = base_dataset();
        let mut record = first["records"][0].clone();
        record["source_product_id"] = json!("two");
        record["source_uri"] = json!("https://example.test/book/two");
        first["records"]
            .as_array_mut()
            .expect("records")
            .push(record);
        let duplicate_findings = validate_dataset(&dataset(first.clone()));
        let duplicate_codes = codes(&duplicate_findings);
        assert!(duplicate_codes.contains(&FindingCode::RecordDuplicateSourceIdentity));
        assert!(duplicate_codes.contains(&FindingCode::RecordDuplicateIsbn));

        let mut second = base_dataset();
        second["provider"] = json!("test_press");
        let findings = validate_datasets(&[dataset(first), dataset(second)]);
        assert!(codes(&findings).contains(&FindingCode::DatasetDuplicateProvider));
    }

    #[test]
    fn coverage_report_counts_reported_gaps() {
        let mut value = base_dataset();
        value["records"][0]["edition"]["isbn_13"] = json!(null);
        value["records"][0]["edition"]["published_on"] = json!(null);
        value["records"][0]["missing_fields"] = json!({"isbn_13": "not present in source"});
        value["records"][0]["cover"] = json!(null);
        value["records"][0]["no_cover_reason"] = json!("not present in source");
        value["records"][0]["storefront_url"] = json!(null);
        value["records"][0]["review_links"] = json!([]);
        value["records"][0]["contributors"] =
            json!([{"name": "Unknown contributor", "role": "author"}]);
        let report = coverage_report(&dataset(value));
        assert_eq!(report.records, 1);
        assert_eq!(report.missing_isbn_with_reason, 1);
        assert_eq!(report.missing_published_on, 1);
        assert_eq!(report.missing_cover_with_reason, 1);
        assert_eq!(report.missing_storefront_url, 1);
        assert_eq!(report.missing_review_links, 1);
        assert_eq!(report.structured_missing_fields, 1);
        assert_eq!(report.unknown_contributor, 1);
    }

    #[test]
    fn governed_sentinel_is_strictly_configurable() {
        let mut value = base_dataset();
        value["records"][0]["contributors"] =
            json!([{"name": "Unknown contributor", "role": "author"}]);
        let governed = dataset(value.clone());
        assert_eq!(validate_dataset(&governed), Vec::new());
        let strict = validate_dataset_with(&governed, &ValidationOptions::strict());
        assert!(
            codes(&strict).contains(&FindingCode::RecordContributorPlaceholder),
            "strict mode should flag the sentinel"
        );
    }
}
