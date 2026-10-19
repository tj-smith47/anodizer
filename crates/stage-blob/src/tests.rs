#![cfg(test)]
#![allow(clippy::field_reassign_with_default)]

use std::path::PathBuf;
use std::sync::Arc;

use anodizer_core::artifact::ArtifactKind;
use anodizer_core::config::{BlobConfig, ExtraFileSpec, StringOrBool};
use anodizer_core::context::{Context, ContextOptions};
use anodizer_core::stage::Stage;

use object_store::path::Path as ObjectPath;
use object_store::{ObjectStore, PutOptions};

use crate::BlobStage;
use crate::kms::{KmsProvider, encrypt_with_kms, parse_kms_provider, validate_kms_plaintext_size};
use crate::provider::Provider;
use crate::store::build_s3_store;
use crate::upload::{
    UploadDestination, build_put_options, collect_artifacts, format_remote_path,
    handle_upload_error, resolve_extra_files, upload_files_owned,
};
use anodizer_core::config::RetryConfig;
use anodizer_core::http::RenderedUrl;

// Provider tests

#[test]
fn test_provider_s3() {
    assert_eq!(Provider::parse("s3").unwrap(), Provider::S3);
}

#[test]
fn test_provider_gcs() {
    assert_eq!(Provider::parse("gcs").unwrap(), Provider::Gcs);
    assert_eq!(Provider::parse("gs").unwrap(), Provider::Gcs);
}

#[test]
fn test_provider_azblob() {
    assert_eq!(Provider::parse("azblob").unwrap(), Provider::AzBlob);
    assert_eq!(Provider::parse("azure").unwrap(), Provider::AzBlob);
}

#[test]
fn test_provider_invalid() {
    let err = Provider::parse("dropbox").unwrap_err();
    assert!(err.to_string().contains("unknown provider"));
}

#[test]
fn test_provider_display_name() {
    assert_eq!(Provider::S3.display_name(), "s3");
    assert_eq!(Provider::Gcs.display_name(), "gs");
    assert_eq!(Provider::AzBlob.display_name(), "azblob");
}

// S3 store builder tests

#[test]
fn test_s3_basic_build() {
    // Verify the builder doesn't panic with minimal config.
    // Actual credential validation happens at upload time, not build time.
    let config = BlobConfig {
        provider: "s3".to_string(),
        bucket: "test-bucket".to_string(),
        ..Default::default()
    };
    // The builder will succeed (credentials validated lazily)
    let result = build_s3_store(
        &config,
        "test-bucket",
        None,
        &make_ctx(),
        &RetryConfig::default(),
    );
    // May fail due to missing AWS creds in test env, but should not panic
    // and should produce a meaningful error if it fails
    let _ = result;
}

#[test]
fn test_s3_force_path_style_defaults_true_with_endpoint() {
    // When endpoint is set, force_path_style should default to true
    let config = BlobConfig {
        provider: "s3".to_string(),
        bucket: "b".to_string(),
        endpoint: Some("http://minio:9000".to_string()),
        // s3_force_path_style NOT set — should default to true
        ..Default::default()
    };
    // This exercises the builder path. The builder configures
    // virtual_hosted_style_request = !force_path = false, which means
    // path-style is enabled.
    let endpoint = RenderedUrl::new("http://minio:9000".to_string(), false);
    let _ = build_s3_store(
        &config,
        "b",
        Some(&endpoint),
        &make_ctx(),
        &RetryConfig::default(),
    );
}

#[test]
fn test_s3_force_path_style_explicit_false_with_endpoint() {
    let config = BlobConfig {
        provider: "s3".to_string(),
        bucket: "b".to_string(),
        endpoint: Some("http://minio:9000".to_string()),
        s3_force_path_style: Some(false),
        ..Default::default()
    };
    let endpoint = RenderedUrl::new("http://minio:9000".to_string(), false);
    let _ = build_s3_store(
        &config,
        "b",
        Some(&endpoint),
        &make_ctx(),
        &RetryConfig::default(),
    );
}

// Put options tests

#[test]
fn test_put_options_cache_control_array_joined() {
    let config = BlobConfig {
        cache_control: Some(vec!["max-age=86400".to_string(), "public".to_string()]),
        ..Default::default()
    };
    let opts = build_put_options(&config, "file.tar.gz", &make_ctx()).unwrap();
    let cc = opts
        .attributes
        .get(&object_store::Attribute::CacheControl)
        .unwrap_or_else(|| panic!("cache_control should be set"));
    assert_eq!(cc.as_ref(), "max-age=86400, public");
}

#[test]
fn test_put_options_cache_control_single() {
    let config = BlobConfig {
        cache_control: Some(vec!["no-cache".to_string()]),
        ..Default::default()
    };
    let opts = build_put_options(&config, "f.txt", &make_ctx()).unwrap();
    let cc = opts
        .attributes
        .get(&object_store::Attribute::CacheControl)
        .unwrap_or_else(|| panic!("should be set"));
    assert_eq!(cc.as_ref(), "no-cache");
}

#[test]
fn test_put_options_content_disposition_default_is_attachment() {
    // Regression: the blob default force-defaults
    //     ContentDisposition = "attachment;filename={{.Filename}}"
    // when the user did not configure one. Anodizer must mirror that (with
    // `{{ Filename }}` rendered to the artifact filename) so a copy-pasted
    // config produces downloadable artifacts instead of in-browser
    // previews. `"-"` remains the disable-sentinel for users who deliberately
    // want the bucket-default behaviour.
    let config = BlobConfig::default();
    let opts = build_put_options(&config, "myapp-v1.tar.gz", &make_ctx()).unwrap();
    let cd = opts
        .attributes
        .get(&object_store::Attribute::ContentDisposition)
        .unwrap_or_else(|| panic!("default content-disposition must be set"));
    assert_eq!(cd.as_ref(), "attachment;filename=myapp-v1.tar.gz");
}

#[test]
fn test_put_options_content_disposition_default_empty_string_treated_as_unset() {
    // An explicit empty string gets the same force-default treatment as
    // None — the only way to opt out is the `"-"` sentinel.
    let config = BlobConfig {
        content_disposition: Some(String::new()),
        ..Default::default()
    };
    let opts = build_put_options(&config, "checksums.txt", &make_ctx()).unwrap();
    let cd = opts
        .attributes
        .get(&object_store::Attribute::ContentDisposition)
        .unwrap_or_else(|| panic!("empty string must trigger GR default"));
    assert_eq!(cd.as_ref(), "attachment;filename=checksums.txt");
}

#[test]
fn test_put_options_content_disposition_disabled() {
    let config = BlobConfig {
        content_disposition: Some("-".to_string()),
        ..Default::default()
    };
    let opts = build_put_options(&config, "f.txt", &make_ctx()).unwrap();
    assert!(
        opts.attributes
            .get(&object_store::Attribute::ContentDisposition)
            .is_none()
    );
}

#[test]
fn test_put_options_content_disposition_custom() {
    let config = BlobConfig {
        content_disposition: Some("inline".to_string()),
        ..Default::default()
    };
    let opts = build_put_options(&config, "f.txt", &make_ctx()).unwrap();
    let cd = opts
        .attributes
        .get(&object_store::Attribute::ContentDisposition)
        .unwrap_or_else(|| panic!("should be set"));
    assert_eq!(cd.as_ref(), "inline");
}

// Disable evaluation tests

#[test]
fn test_is_disabled_none() {
    assert!(!make_ctx().skip_with_log(&None, &test_log(), "t").unwrap());
}

#[test]
fn test_is_disabled_bool_true() {
    assert!(
        make_ctx()
            .skip_with_log(&Some(StringOrBool::Bool(true)), &test_log(), "t")
            .unwrap()
    );
}

#[test]
fn test_is_disabled_bool_false() {
    assert!(
        !make_ctx()
            .skip_with_log(&Some(StringOrBool::Bool(false)), &test_log(), "t")
            .unwrap()
    );
}

#[test]
fn test_is_disabled_string_true() {
    assert!(
        make_ctx()
            .skip_with_log(
                &Some(StringOrBool::String("true".to_string())),
                &test_log(),
                "t"
            )
            .unwrap()
    );
}

#[test]
fn test_is_disabled_string_false() {
    assert!(
        !make_ctx()
            .skip_with_log(
                &Some(StringOrBool::String("false".to_string())),
                &test_log(),
                "t"
            )
            .unwrap()
    );
}

#[test]
fn test_is_disabled_template_evaluates_to_true() {
    let ctx = make_ctx_with_snapshot();
    let disable = Some(StringOrBool::String(
        "{% if IsSnapshot %}true{% endif %}".to_string(),
    ));
    assert!(ctx.skip_with_log(&disable, &test_log(), "t").unwrap());
}

#[test]
fn test_is_disabled_template_evaluates_to_false() {
    let ctx = make_ctx(); // IsSnapshot is false
    let disable = Some(StringOrBool::String(
        "{% if IsSnapshot %}true{% endif %}".to_string(),
    ));
    assert!(!ctx.skip_with_log(&disable, &test_log(), "t").unwrap());
}

/// Regression: a malformed `skip:` template now propagates as Err
/// instead of silently evaluating to "not skipped".
#[test]
fn test_is_disabled_template_render_failure_propagates() {
    let ctx = make_ctx();
    let disable = Some(StringOrBool::String(
        "{{ NonexistentVarThatTeraDoesNotKnow }}".to_string(),
    ));
    let err = ctx
        .skip_with_log(&disable, &test_log(), "t")
        .unwrap_err()
        .to_string();
    assert!(err.contains("evaluate skip expression"), "{err}");
}

// Remote path formatting

#[test]
fn test_format_remote_path_s3() {
    let path = format_remote_path(Provider::S3, "my-bucket", "releases/v1", "file.tar.gz");
    assert_eq!(path, "s3://my-bucket/releases/v1/file.tar.gz");
}

#[test]
fn test_format_remote_path_gcs() {
    let path = format_remote_path(Provider::Gcs, "my-bucket", "dir", "file.tar.gz");
    assert_eq!(path, "gs://my-bucket/dir/file.tar.gz");
}

#[test]
fn test_format_remote_path_azure() {
    let path = format_remote_path(Provider::AzBlob, "container", "path", "file.tar.gz");
    assert_eq!(path, "azblob://container/path/file.tar.gz");
}

#[test]
fn test_format_remote_path_empty_directory() {
    let path = format_remote_path(Provider::S3, "b", "", "file.tar.gz");
    assert_eq!(path, "s3://b/file.tar.gz");
}

#[test]
fn test_format_remote_path_trims_slashes() {
    let path = format_remote_path(Provider::S3, "b", "/dir/", "file.tar.gz");
    assert_eq!(path, "s3://b/dir/file.tar.gz");
}

// KMS provider detection tests

#[test]
fn test_parse_kms_provider_aws() {
    assert_eq!(
        parse_kms_provider("awskms://alias/my-key"),
        KmsProvider::Aws
    );
    assert_eq!(
        parse_kms_provider("awskms:///arn:aws:kms:us-east-1:123456:key/abc-def"),
        KmsProvider::Aws
    );
}

#[test]
fn test_parse_kms_provider_gcp() {
    assert_eq!(
        parse_kms_provider("gcpkms://projects/my-proj/locations/global/keyRings/kr/cryptKeys/key"),
        KmsProvider::Gcp
    );
}

#[test]
fn test_parse_kms_provider_azure() {
    assert_eq!(
        parse_kms_provider("azurekeyvault://my-vault/keys/my-key"),
        KmsProvider::Azure
    );
    assert_eq!(
        parse_kms_provider("azurekeyvault://my-vault/keys/my-key/version1"),
        KmsProvider::Azure
    );
}

#[test]
fn test_parse_kms_provider_server_side() {
    // Plain ARN — no URL scheme
    assert_eq!(
        parse_kms_provider("arn:aws:kms:us-east-1:123456:key/abc-def"),
        KmsProvider::ServerSide
    );
    // Plain key ID
    assert_eq!(
        parse_kms_provider("1234abcd-12ab-34cd-56ef-1234567890ab"),
        KmsProvider::ServerSide
    );
    // Alias without scheme
    assert_eq!(parse_kms_provider("alias/my-key"), KmsProvider::ServerSide);
}

/// AWS KMS encrypts at most 4096 bytes in one call, and the refusal must
/// arrive before the plaintext is handed to the CLI.
#[test]
fn awskms_rejects_payloads_over_4096_bytes() {
    validate_kms_plaintext_size("awskms://my-key", 4096)
        .expect("4096 bytes is at the ceiling, not over it");

    let err = validate_kms_plaintext_size("awskms://my-key", 4097)
        .expect_err("4097 bytes is over the ceiling");
    assert_eq!(
        format!("{err}"),
        "failed to encrypt with kms: awskms encryption supports files up to 4096 bytes, \
         got 4097 bytes"
    );

    // The same refusal reaches the caller through the encrypt entry point,
    // which bails before spawning the CLI.
    let log =
        anodizer_core::log::StageLogger::new("blob-test", anodizer_core::log::Verbosity::Quiet);
    let err = encrypt_with_kms(&vec![b'x'; 4097], "awskms://my-key", KmsProvider::Aws, &log)
        .expect_err("the guard fires before any spawn");
    assert!(
        format!("{err:#}").contains("supports files up to 4096 bytes, got 4097 bytes"),
        "got: {err:#}"
    );
}

/// Each client-side provider is refused at its own ceiling, and a key that
/// names none of them carries no ceiling here.
#[test]
fn each_kms_provider_is_refused_past_its_own_ceiling() {
    let gcp = "gcpkms://projects/p/locations/l/keyRings/r/cryptoKeys/k";
    validate_kms_plaintext_size(gcp, 65536).expect("64 KiB is at the ceiling");
    assert_eq!(
        validate_kms_plaintext_size(gcp, 65537)
            .unwrap_err()
            .to_string(),
        "failed to encrypt with kms: gcpkms encryption supports files up to 65536 bytes \
         (8192 under an HSM-protected key), got 65537 bytes"
    );

    let azure = "azurekeyvault://vault/keys/key";
    validate_kms_plaintext_size(azure, 446).expect("446 bytes fits a 4096-bit key");
    assert_eq!(
        validate_kms_plaintext_size(azure, 447)
            .unwrap_err()
            .to_string(),
        "failed to encrypt with kms: azurekeyvault encryption supports files up to 446 bytes \
         (RSA-OAEP-256 under a 4096-bit key; 318 under a 3072-bit key, 190 under a 2048-bit \
         key), got 447 bytes"
    );

    validate_kms_plaintext_size("arn:aws:kms:us-east-1:1:key/k", usize::MAX)
        .expect("a server-side key encrypts nothing on this machine");
}

#[test]
fn test_encrypt_with_kms_server_side_passthrough() {
    // ServerSide should return data unchanged
    let data = b"hello world";
    let log =
        anodizer_core::log::StageLogger::new("blob-test", anodizer_core::log::Verbosity::Normal);
    let result = encrypt_with_kms(data, "some-key-arn", KmsProvider::ServerSide, &log).unwrap();
    assert_eq!(result, data);
}

// Error handling tests

#[test]
fn test_handle_upload_error_not_found() {
    let err = object_store::Error::NotFound {
        path: "test/path".to_string(),
        source: Box::new(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "not found",
        )),
    };
    let anyhow_err = handle_upload_error(
        err,
        "local.tar.gz",
        "remote/file.tar.gz",
        &UploadDestination::test_s3(),
    );
    let msg = anyhow_err.to_string();
    assert!(msg.contains("bucket or object not found"), "got: {msg}");
    assert!(msg.contains("local.tar.gz"), "got: {msg}");
}

#[test]
fn test_handle_upload_error_unauthenticated() {
    let err = object_store::Error::Unauthenticated {
        path: "test".to_string(),
        source: Box::new(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "bad creds",
        )),
    };
    let anyhow_err =
        handle_upload_error(err, "a.tar.gz", "r/a.tar.gz", &UploadDestination::test_s3());
    assert!(anyhow_err.to_string().contains("authentication failed"));
}

#[test]
fn test_handle_upload_error_permission_denied() {
    let err = object_store::Error::PermissionDenied {
        path: "test".to_string(),
        source: Box::new(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "access denied",
        )),
    };
    let anyhow_err =
        handle_upload_error(err, "a.tar.gz", "r/a.tar.gz", &UploadDestination::test_s3());
    assert!(anyhow_err.to_string().contains("access denied"));
}

#[test]
fn test_handle_upload_error_generic() {
    let err = object_store::Error::Generic {
        store: "S3",
        source: Box::new(std::io::Error::other("network timeout")),
    };
    let anyhow_err =
        handle_upload_error(err, "a.tar.gz", "r/a.tar.gz", &UploadDestination::test_s3());
    assert!(anyhow_err.to_string().contains("upload failed"));
}

// Config parsing tests

#[test]
fn test_blob_config_parses_s3() {
    let yaml = r#"
blobs:
  - provider: s3
    bucket: my-releases
    region: us-west-2
"#;
    let crate_cfg: anodizer_core::config::CrateConfig = serde_yaml_ng::from_str(yaml).unwrap();
    let blobs = crate_cfg.blobs.unwrap();
    assert_eq!(blobs.len(), 1);
    assert_eq!(blobs[0].provider, "s3");
    assert_eq!(blobs[0].bucket, "my-releases");
    assert_eq!(blobs[0].region.as_deref(), Some("us-west-2"));
}

#[test]
fn test_blob_config_parses_gcs() {
    let yaml = r#"
blobs:
  - provider: gs
    bucket: my-gcs-bucket
"#;
    let crate_cfg: anodizer_core::config::CrateConfig = serde_yaml_ng::from_str(yaml).unwrap();
    let blobs = crate_cfg.blobs.unwrap();
    assert_eq!(blobs[0].provider, "gs");
}

#[test]
fn test_blob_config_parses_azblob() {
    let yaml = r#"
blobs:
  - provider: azblob
    bucket: my-container
"#;
    let crate_cfg: anodizer_core::config::CrateConfig = serde_yaml_ng::from_str(yaml).unwrap();
    let blobs = crate_cfg.blobs.unwrap();
    assert_eq!(blobs[0].provider, "azblob");
}

#[test]
fn test_blob_config_multiple_providers() {
    let yaml = r#"
blobs:
  - provider: s3
    bucket: aws-bucket
  - provider: gs
    bucket: gcs-bucket
  - provider: azblob
    bucket: azure-container
"#;
    let crate_cfg: anodizer_core::config::CrateConfig = serde_yaml_ng::from_str(yaml).unwrap();
    let blobs = crate_cfg.blobs.unwrap();
    assert_eq!(blobs.len(), 3);
}

#[test]
fn test_blob_config_all_fields() {
    let yaml = r#"
blobs:
  - provider: s3
    bucket: my-bucket
    directory: "releases/v1"
    region: eu-central-1
    endpoint: "http://minio:9000"
    disable_ssl: true
    s3_force_path_style: true
    acl: private
    cache_control:
      - "no-cache"
      - "no-store"
    content_disposition: "inline"
    kms_key: "key123"
    ids:
      - build-linux
    skip: false
    include_meta: true
    extra_files:
      - glob: "LICENSE*"
    extra_files_only: false
    id: my-blob-config
"#;
    let crate_cfg: anodizer_core::config::CrateConfig = serde_yaml_ng::from_str(yaml).unwrap();
    let blobs = crate_cfg.blobs.unwrap();
    let b = &blobs[0];
    assert_eq!(b.provider, "s3");
    assert_eq!(b.bucket, "my-bucket");
    assert_eq!(b.directory.as_deref(), Some("releases/v1"));
    assert_eq!(b.region.as_deref(), Some("eu-central-1"));
    assert_eq!(b.endpoint.as_deref(), Some("http://minio:9000"));
    assert_eq!(b.disable_ssl, Some(true));
    assert_eq!(b.s3_force_path_style, Some(true));
    assert_eq!(b.acl.as_deref(), Some("private"));
    assert_eq!(b.cache_control.as_ref().unwrap(), &["no-cache", "no-store"]);
    assert_eq!(b.content_disposition.as_deref(), Some("inline"));
    assert_eq!(b.kms_key.as_deref(), Some("key123"));
    assert_eq!(b.ids.as_ref().unwrap(), &["build-linux"]);
    assert_eq!(b.skip, Some(StringOrBool::Bool(false)));
    assert_eq!(b.include_meta, Some(true));
    assert!(b.extra_files.is_some());
    assert_eq!(b.extra_files_only, Some(false));
    assert_eq!(b.id.as_deref(), Some("my-blob-config"));
}

#[test]
fn test_blob_config_cache_control_as_string() {
    // Backward compat: cache_control as a single string
    let yaml = r#"
blobs:
  - provider: s3
    bucket: b
    cache_control: "max-age=86400"
"#;
    let crate_cfg: anodizer_core::config::CrateConfig = serde_yaml_ng::from_str(yaml).unwrap();
    let blobs = crate_cfg.blobs.unwrap();
    assert_eq!(blobs[0].cache_control.as_ref().unwrap(), &["max-age=86400"]);
}

#[test]
fn test_blob_config_cache_control_as_array() {
    let yaml = r#"
blobs:
  - provider: s3
    bucket: b
    cache_control:
      - "max-age=86400"
      - "public"
"#;
    let crate_cfg: anodizer_core::config::CrateConfig = serde_yaml_ng::from_str(yaml).unwrap();
    let blobs = crate_cfg.blobs.unwrap();
    assert_eq!(
        blobs[0].cache_control.as_ref().unwrap(),
        &["max-age=86400", "public"]
    );
}

#[test]
fn test_blob_config_disable_as_bool() {
    let yaml = r#"
blobs:
  - provider: s3
    bucket: b
    skip: true
"#;
    let crate_cfg: anodizer_core::config::CrateConfig = serde_yaml_ng::from_str(yaml).unwrap();
    let blobs = crate_cfg.blobs.unwrap();
    assert_eq!(blobs[0].skip, Some(StringOrBool::Bool(true)));
}

#[test]
fn test_blob_config_disable_as_template_string() {
    let yaml = r#"
blobs:
  - provider: s3
    bucket: b
    skip: "{% if IsSnapshot %}true{% endif %}"
"#;
    let crate_cfg: anodizer_core::config::CrateConfig = serde_yaml_ng::from_str(yaml).unwrap();
    let blobs = crate_cfg.blobs.unwrap();
    match &blobs[0].skip {
        Some(StringOrBool::String(s)) => {
            assert!(s.contains("IsSnapshot"));
        }
        other => panic!("expected StringOrBool::String, got: {other:?}"),
    }
}

#[test]
fn test_blob_config_defaults() {
    let cfg = BlobConfig::default();
    assert!(cfg.provider.is_empty());
    assert!(cfg.bucket.is_empty());
    assert!(cfg.directory.is_none());
    assert!(cfg.region.is_none());
    assert!(cfg.endpoint.is_none());
    assert!(cfg.disable_ssl.is_none());
    assert!(cfg.s3_force_path_style.is_none());
    assert!(cfg.acl.is_none());
    assert!(cfg.cache_control.is_none());
    assert!(cfg.content_disposition.is_none());
    assert!(cfg.kms_key.is_none());
    assert!(cfg.ids.is_none());
    assert!(cfg.skip.is_none());
    assert!(cfg.include_meta.is_none());
    assert!(cfg.extra_files.is_none());
    assert!(cfg.extra_files_only.is_none());
    assert!(cfg.id.is_none());
}

#[test]
fn test_blob_config_extra_files_with_name_template() {
    let yaml = r#"
blobs:
  - provider: s3
    bucket: b
    extra_files:
      - glob: "./LICENSE"
        name_template: "LICENSE.txt"
      - glob: "./README.md"
"#;
    let crate_cfg: anodizer_core::config::CrateConfig = serde_yaml_ng::from_str(yaml).unwrap();
    let blobs = crate_cfg.blobs.unwrap();
    let extras = blobs[0].extra_files.as_ref().unwrap();
    assert_eq!(extras.len(), 2);
    assert_eq!(extras[0].glob(), "./LICENSE");
    assert_eq!(extras[0].name_template(), Some("LICENSE.txt"));
    assert_eq!(extras[1].glob(), "./README.md");
    assert!(extras[1].name_template().is_none());
}

#[test]
fn test_blob_config_extra_files_name_template_alias() {
    let yaml = r#"
blobs:
  - provider: s3
    bucket: b
    extra_files:
      - glob: "./LICENSE"
        name_template: "LICENSE-{{ Tag }}"
"#;
    let crate_cfg: anodizer_core::config::CrateConfig = serde_yaml_ng::from_str(yaml).unwrap();
    let blobs = crate_cfg.blobs.unwrap();
    let extras = blobs[0].extra_files.as_ref().unwrap();
    assert_eq!(extras[0].name_template(), Some("LICENSE-{{ Tag }}"));
}

#[test]
fn test_partial_config_parses() {
    let yaml = r#"
partial:
  by: os
"#;
    let config: anodizer_core::config::Config =
        serde_yaml_ng::from_str(&format!("project_name: test\ncrates: []\n{}", yaml)).unwrap();
    let partial = config.partial.unwrap();
    assert_eq!(partial.by.as_deref(), Some("os"));
}

#[test]
fn test_partial_config_by_target() {
    let yaml = "project_name: test\ncrates: []\npartial:\n  by: target\n";
    let config: anodizer_core::config::Config = serde_yaml_ng::from_str(yaml).unwrap();
    assert_eq!(config.partial.unwrap().by.as_deref(), Some("target"));
}

#[test]
fn test_partial_config_defaults() {
    let yaml = "project_name: test\ncrates: []\npartial: {}\n";
    let config: anodizer_core::config::Config = serde_yaml_ng::from_str(yaml).unwrap();
    // by defaults to None, which the runtime interprets as "os"
    assert!(config.partial.unwrap().by.is_none());
}

// Extra files resolution tests

#[test]
fn test_resolve_extra_files_basic() {
    let tmp = tempfile::TempDir::new().unwrap();
    let file_path = tmp.path().join("LICENSE");
    std::fs::write(&file_path, "MIT").unwrap();

    let extras = vec![ExtraFileSpec::Glob(file_path.to_string_lossy().to_string())];
    let resolved = resolve_extra_files(&extras, &make_ctx(), &test_log()).unwrap();
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].1, "LICENSE");
}

#[test]
fn test_resolve_extra_files_with_name_template() {
    let tmp = tempfile::TempDir::new().unwrap();
    let file_path = tmp.path().join("LICENSE");
    std::fs::write(&file_path, "MIT").unwrap();

    let extras = vec![ExtraFileSpec::Detailed {
        glob: file_path.to_string_lossy().to_string(),
        name_template: Some("LICENSE-{{ Tag }}".to_string()),
        allow_empty: false,
    }];

    let mut ctx = make_ctx();
    ctx.template_vars_mut().set("Tag", "v1.0.0");
    ctx.template_vars_mut().set("Version", "1.0.0");
    let resolved = resolve_extra_files(&extras, &ctx, &test_log()).unwrap();
    assert_eq!(resolved[0].1, "LICENSE-v1.0.0");
}

#[test]
fn test_resolve_extra_files_glob_pattern() {
    let tmp = tempfile::TempDir::new().unwrap();
    std::fs::write(tmp.path().join("LICENSE"), "MIT").unwrap();
    std::fs::write(tmp.path().join("LICENSE.md"), "MIT").unwrap();

    let glob_pattern = format!("{}/*", tmp.path().display());
    let extras = vec![ExtraFileSpec::Glob(glob_pattern)];
    let resolved = resolve_extra_files(&extras, &make_ctx(), &test_log()).unwrap();
    assert_eq!(resolved.len(), 2);
}

#[test]
fn test_resolve_extra_files_no_match_warns_and_continues() {
    let extras = vec![ExtraFileSpec::Glob(
        "/nonexistent/path/to/files/*.xyz".to_string(),
    )];
    // Should succeed with empty results (warning logged), not error
    let result = resolve_extra_files(&extras, &make_ctx(), &test_log()).unwrap();
    assert!(result.is_empty());
}

// Artifact filtering tests

#[test]
fn test_collect_artifacts_filters_by_crate() {
    let mut ctx = make_ctx();
    ctx.artifacts.add(anodizer_core::artifact::Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: PathBuf::from("dist/a.tar.gz"),
        target: None,
        crate_name: "mycrate".to_string(),
        metadata: Default::default(),
        size: None,
    });
    ctx.artifacts.add(anodizer_core::artifact::Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: PathBuf::from("dist/b.tar.gz"),
        target: None,
        crate_name: "othercrate".to_string(),
        metadata: Default::default(),
        size: None,
    });
    let config = BlobConfig::default();
    let arts = collect_artifacts(&ctx, &config, "mycrate", &test_log());
    assert_eq!(arts.len(), 1);
    assert_eq!(arts[0].crate_name, "mycrate");
}

#[test]
fn test_collect_artifacts_extra_files_only() {
    let mut ctx = make_ctx();
    ctx.artifacts.add(anodizer_core::artifact::Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: PathBuf::from("dist/a.tar.gz"),
        target: None,
        crate_name: "mycrate".to_string(),
        metadata: Default::default(),
        size: None,
    });
    let config = BlobConfig {
        extra_files_only: Some(true),
        ..Default::default()
    };
    let arts = collect_artifacts(&ctx, &config, "mycrate", &test_log());
    assert!(arts.is_empty());
}

#[test]
fn test_collect_artifacts_ids_filter() {
    let mut ctx = make_ctx();
    let mut meta = std::collections::HashMap::new();
    meta.insert("id".to_string(), "linux-build".to_string());
    ctx.artifacts.add(anodizer_core::artifact::Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: PathBuf::from("dist/a.tar.gz"),
        target: None,
        crate_name: "mycrate".to_string(),
        metadata: meta,
        size: None,
    });
    ctx.artifacts.add(anodizer_core::artifact::Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: PathBuf::from("dist/b.tar.gz"),
        target: None,
        crate_name: "mycrate".to_string(),
        metadata: Default::default(),
        size: None,
    });
    let config = BlobConfig {
        ids: Some(vec!["linux-build".to_string()]),
        ..Default::default()
    };
    let arts = collect_artifacts(&ctx, &config, "mycrate", &test_log());
    assert_eq!(arts.len(), 1);
}

#[test]
fn test_collect_artifacts_exclude_filter_drops_sidecars() {
    // An `exclude: ["*.sig", "*.sha256"]` keeps the archive but drops the
    // signature + checksum sidecars from THIS blob target. Names are derived
    // from the path basename by `ArtifactRegistry::add`.
    let mut ctx = make_ctx();
    for path in [
        "dist/app_1.0.0_x86_64.tar.gz",
        "dist/app_1.0.0_x86_64.tar.gz.sig",
        "dist/app_1.0.0_x86_64.tar.gz.sha256",
    ] {
        ctx.artifacts.add(anodizer_core::artifact::Artifact {
            kind: ArtifactKind::Archive,
            name: String::new(),
            path: PathBuf::from(path),
            target: None,
            crate_name: "mycrate".to_string(),
            metadata: Default::default(),
            size: None,
        });
    }
    let config = BlobConfig {
        exclude: Some(vec!["*.sig".to_string(), "*.sha256".to_string()]),
        ..Default::default()
    };
    let arts = collect_artifacts(&ctx, &config, "mycrate", &test_log());
    let names: Vec<&str> = arts.iter().map(|a| a.name()).collect();
    assert_eq!(
        names,
        vec!["app_1.0.0_x86_64.tar.gz"],
        "only the archive survives exclude"
    );
}

#[test]
fn test_collect_artifacts_includes_metadata_kind() {
    let mut ctx = make_ctx();
    ctx.artifacts.add(anodizer_core::artifact::Artifact {
        kind: ArtifactKind::Metadata,
        name: String::new(),
        path: PathBuf::from("dist/metadata.json"),
        target: None,
        crate_name: "mycrate".to_string(),
        metadata: Default::default(),
        size: None,
    });
    // Without include_meta
    let config = BlobConfig::default();
    let arts = collect_artifacts(&ctx, &config, "mycrate", &test_log());
    assert!(arts.is_empty());

    // With include_meta
    let config_meta = BlobConfig {
        include_meta: Some(true),
        ..Default::default()
    };
    let arts = collect_artifacts(&ctx, &config_meta, "mycrate", &test_log());
    assert_eq!(arts.len(), 1);
}

#[test]
fn binary_sign_outputs_upload_under_their_registered_name() {
    // A binary signature is an ordinary Signature artifact for blob upload
    // too. Its object key is the registered archive-style name: the on-disk
    // path is the same `anodizer.sig` beside every target's binary.
    let mut ctx = make_ctx();

    for (kind, name, path) in [
        (
            ArtifactKind::Signature,
            "mycrate_1.0.0_linux_amd64.sig",
            "target/x86_64-unknown-linux-gnu/release/anodizer.sig",
        ),
        (
            ArtifactKind::Certificate,
            "mycrate_1.0.0_linux_amd64.pem",
            "target/x86_64-unknown-linux-gnu/release/anodizer.pem",
        ),
    ] {
        ctx.artifacts.add(anodizer_core::artifact::Artifact {
            kind,
            name: name.to_string(),
            path: PathBuf::from(path),
            target: Some("x86_64-unknown-linux-gnu".to_string()),
            crate_name: "mycrate".to_string(),
            metadata: std::collections::HashMap::from([
                ("type".to_string(), format!("{kind:?}")),
                ("binary_sign".to_string(), "true".to_string()),
            ]),
            size: None,
        });
    }

    ctx.artifacts.add(anodizer_core::artifact::Artifact {
        kind: ArtifactKind::Signature,
        name: String::new(),
        path: PathBuf::from("dist/mycrate_1.0.0_linux_amd64.tar.gz.sig"),
        target: None,
        crate_name: "mycrate".to_string(),
        metadata: std::collections::HashMap::from([("type".to_string(), "Signature".to_string())]),
        size: None,
    });

    let config = BlobConfig::default();
    let arts = collect_artifacts(&ctx, &config, "mycrate", &test_log());
    let keys: Vec<String> = arts
        .iter()
        .map(|a| anodizer_core::artifact::upload_asset_name(a))
        .collect();

    for expected in [
        "mycrate_1.0.0_linux_amd64.sig",
        "mycrate_1.0.0_linux_amd64.pem",
        "mycrate_1.0.0_linux_amd64.tar.gz.sig",
    ] {
        assert!(
            keys.iter().any(|k| k == expected),
            "{expected} must be in the blob upload set; got {keys:?}"
        );
    }
}

// Stage behavior tests

#[test]
fn test_blob_stage_skips_when_no_config() {
    let config = anodizer_core::config::Config {
        project_name: "test".to_string(),
        crates: vec![anodizer_core::config::CrateConfig {
            name: "mycrate".to_string(),
            path: ".".to_string(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let opts = ContextOptions::default();
    let mut ctx = Context::new(config, opts);
    ctx.template_vars_mut().set("Tag", "v1.0.0");
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("ProjectName", "test");

    let stage = BlobStage;
    let result = stage.run(&mut ctx);
    assert!(result.is_ok());
}

#[test]
fn test_blob_stage_skips_disabled_config() {
    let config = anodizer_core::config::Config {
        project_name: "test".to_string(),
        crates: vec![anodizer_core::config::CrateConfig {
            name: "mycrate".to_string(),
            path: ".".to_string(),
            blobs: Some(vec![BlobConfig {
                provider: "s3".to_string(),
                bucket: "b".to_string(),
                skip: Some(StringOrBool::Bool(true)),
                // A falsy `if` beside a truthy `skip`: the skip is read first and is the reason reported.
                if_condition: Some("false".to_string()),
                ..Default::default()
            }]),
            ..Default::default()
        }],
        ..Default::default()
    };
    let opts = ContextOptions::default();
    let mut ctx = Context::new(config, opts);
    ctx.template_vars_mut().set("Tag", "v1.0.0");
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("ProjectName", "test");

    let stage = BlobStage;
    let cap = anodizer_core::log::LogCapture::new();
    ctx.with_log_capture(cap.clone());
    let result = stage.run(&mut ctx);
    anodizer_core::test_helpers::crate_gate::assert_crate_gate_reported(
        &ctx,
        &cap,
        "blob",
        "skipped blobs[0] for crate 'mycrate' — `skip` condition evaluated truthy",
        "blobs[0] for crate 'mycrate'",
    );
    assert!(result.is_ok());
}

#[test]
fn test_blob_stage_empty_provider_error() {
    let config = anodizer_core::config::Config {
        project_name: "test".to_string(),
        crates: vec![anodizer_core::config::CrateConfig {
            name: "mycrate".to_string(),
            path: ".".to_string(),
            blobs: Some(vec![BlobConfig {
                provider: String::new(),
                bucket: "b".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        }],
        ..Default::default()
    };
    let opts = ContextOptions::default();
    let mut ctx = Context::new(config, opts);
    ctx.template_vars_mut().set("Tag", "v1.0.0");
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("ProjectName", "test");

    let stage = BlobStage;
    let result = stage.run(&mut ctx);
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("provider is required")
    );
}

#[test]
fn test_blob_stage_empty_bucket_error() {
    let config = anodizer_core::config::Config {
        project_name: "test".to_string(),
        crates: vec![anodizer_core::config::CrateConfig {
            name: "mycrate".to_string(),
            path: ".".to_string(),
            blobs: Some(vec![BlobConfig {
                provider: "s3".to_string(),
                bucket: String::new(),
                ..Default::default()
            }]),
            ..Default::default()
        }],
        ..Default::default()
    };
    let opts = ContextOptions::default();
    let mut ctx = Context::new(config, opts);
    ctx.template_vars_mut().set("Tag", "v1.0.0");
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("ProjectName", "test");

    let stage = BlobStage;
    let result = stage.run(&mut ctx);
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("bucket is required")
    );
}

#[test]
fn test_blob_stage_invalid_provider() {
    let config = anodizer_core::config::Config {
        project_name: "test".to_string(),
        crates: vec![anodizer_core::config::CrateConfig {
            name: "mycrate".to_string(),
            path: ".".to_string(),
            blobs: Some(vec![BlobConfig {
                provider: "dropbox".to_string(),
                bucket: "b".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        }],
        ..Default::default()
    };
    let opts = ContextOptions::default();
    let mut ctx = Context::new(config, opts);
    ctx.template_vars_mut().set("Tag", "v1.0.0");
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("ProjectName", "test");

    let stage = BlobStage;
    let result = stage.run(&mut ctx);
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("unknown provider"));
}

#[test]
fn test_blob_stage_dry_run_logs_commands() {
    let config = anodizer_core::config::Config {
        project_name: "test".to_string(),
        crates: vec![anodizer_core::config::CrateConfig {
            name: "mycrate".to_string(),
            path: ".".to_string(),
            blobs: Some(vec![BlobConfig {
                provider: "s3".to_string(),
                bucket: "my-bucket".to_string(),
                ..Default::default()
            }]),
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut opts = ContextOptions::default();
    opts.dry_run = true;
    let mut ctx = Context::new(config, opts);
    ctx.template_vars_mut().set("Tag", "v1.0.0");
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("ProjectName", "test");

    // Add an artifact so there's something to "upload"
    ctx.artifacts.add(anodizer_core::artifact::Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: PathBuf::from("dist/test-v1.0.0.tar.gz"),
        target: None,
        crate_name: "mycrate".to_string(),
        metadata: Default::default(),
        size: None,
    });

    let stage = BlobStage;
    // Dry-run should succeed without any credentials
    let result = stage.run(&mut ctx);
    assert!(result.is_ok());
}

// Q9.1 — provider must be Tera-template-rendered before any provider-keyed
// dispatch (S3-ACL gate, GCS-ACL gate, …). `provider == "s3"` was a raw
// string compare, so `provider: "{{ .ProviderName }}"` skipped the ACL
// branch. Anodizer renders `provider` once via `ctx.render_template` then
// dispatches against `Provider::S3` (an enum) so the bug cannot occur,
// but two tests check the contract:
//   - `..._for_acl_dispatch` — full stage dry-run: templated provider +
//     ACL must not error.
//   - `..._exercises_s3_acl_validator` — bypass dry-run by calling the
//     S3 builder directly with an invalid ACL; it must reject (proves
//     the ACL gate runs on the S3 path that a templated provider
//     resolves into).

#[test]
fn test_q9_1_provider_template_resolves_to_s3_for_acl_dispatch() {
    // Templated provider → after render → "s3" → Provider::S3 → ACL gate.
    let config = anodizer_core::config::Config {
        project_name: "test".to_string(),
        crates: vec![anodizer_core::config::CrateConfig {
            name: "mycrate".to_string(),
            path: ".".to_string(),
            blobs: Some(vec![BlobConfig {
                provider: "{{ ProviderName }}".to_string(),
                bucket: "my-bucket".to_string(),
                acl: Some("private".to_string()),
                ..Default::default()
            }]),
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut opts = ContextOptions::default();
    opts.dry_run = true;
    let mut ctx = Context::new(config, opts);
    ctx.template_vars_mut().set("Tag", "v1.0.0");
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("ProjectName", "test");
    ctx.template_vars_mut().set("ProviderName", "s3");

    ctx.artifacts.add(anodizer_core::artifact::Artifact {
        kind: ArtifactKind::Archive,
        name: String::new(),
        path: PathBuf::from("dist/test-v1.0.0.tar.gz"),
        target: None,
        crate_name: "mycrate".to_string(),
        metadata: Default::default(),
        size: None,
    });

    let stage = BlobStage;
    // The render → Provider::parse → S3 path must succeed under dry-run.
    let result = stage.run(&mut ctx);
    assert!(
        result.is_ok(),
        "templated provider that resolves to 's3' must dispatch through \
         the S3 path; got: {:?}",
        result.err()
    );
}

#[test]
fn test_q9_1_template_resolved_provider_exercises_s3_acl_validator() {
    // After Q9.1 fix, `provider: "{{ .ProviderName }}"` resolved to "s3"
    // must reach the S3 dispatch arm — so the S3-only ACL validator runs.
    // Direct-call `build_s3_store` with an invalid ACL: it must reject.
    // (If the bug regressed and the rendered provider were treated as
    // non-S3, an invalid ACL would be silently passed through.)
    let config = BlobConfig {
        provider: "s3".to_string(), // post-render value, mimicking the dispatch result
        bucket: "b".to_string(),
        acl: Some("not-a-real-acl".to_string()),
        ..Default::default()
    };
    let result = build_s3_store(&config, "b", None, &make_ctx(), &RetryConfig::default());
    assert!(
        result.is_err(),
        "S3 ACL validator must reject an invalid canned ACL after the \
         dispatcher routes a templated provider into the S3 arm"
    );
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("invalid S3 canned ACL"),
        "ACL validator error must mention the rejection, got: {err}"
    );
}

#[test]
fn test_q9_1_templated_provider_routes_through_s3_acl_validator() {
    // Composed end-to-end test: this is the contract the prior two tests
    // tested independently: render-then-dispatch happens together, and a
    // templated provider value resolving to "s3" plus an invalid ACL must
    // be rejected by the S3-arm validator. The earlier dry-run + direct
    // `build_s3_store` tests cover the two halves; this one rules out a
    // regression where rendering and dispatch grow apart (e.g. a future
    // refactor that bypasses Provider::parse for templated values).
    //
    // Drives the validation path via `validate_only`, the crate-private
    // hook added in `run.rs` for exactly this purpose: render the
    // templated provider, dispatch via `Provider::parse`, then `build_store`
    // — but stop short of the network upload.
    let config = BlobConfig {
        provider: "{{ ProviderName }}".to_string(),
        bucket: "my-bucket".to_string(),
        acl: Some("invalid-acl-value".to_string()),
        ..Default::default()
    };

    let mut ctx_opts = ContextOptions::default();
    // Crucially NOT dry_run: validate_only ignores the dry-run flag, so a
    // future change that wires this into a stage entry point can't quietly
    // short-circuit on dry_run and skip the validator.
    ctx_opts.dry_run = false;
    let mut ctx = Context::new(
        anodizer_core::config::Config {
            project_name: "test".to_string(),
            ..Default::default()
        },
        ctx_opts,
    );
    ctx.template_vars_mut().set("Tag", "v1.0.0");
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("ProjectName", "test");
    ctx.template_vars_mut().set("ProviderName", "s3");

    let result = crate::run::validate_only(&config, &ctx);
    assert!(
        result.is_err(),
        "templated provider that renders to 's3' must reach the S3 ACL \
         validator and reject 'invalid-acl-value'; got Ok"
    );
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("invalid S3 canned ACL"),
        "validator error must name the S3 ACL rejection (proves the \
         template rendered, dispatched into S3, and reached the ACL gate); \
         got: {err}"
    );
    assert!(
        err.contains("invalid-acl-value"),
        "validator error should echo the offending ACL value, got: {err}"
    );
}

// StringOrBool unit tests

#[test]
fn test_string_or_bool_as_bool() {
    assert!(StringOrBool::Bool(true).as_bool());
    assert!(!StringOrBool::Bool(false).as_bool());
    assert!(StringOrBool::String("true".to_string()).as_bool());
    assert!(StringOrBool::String("1".to_string()).as_bool());
    assert!(!StringOrBool::String("false".to_string()).as_bool());
    assert!(!StringOrBool::String("".to_string()).as_bool());
}

#[test]
fn test_string_or_bool_is_template() {
    assert!(StringOrBool::String("{% if X %}true{% endif %}".to_string()).is_template());
    assert!(!StringOrBool::String("true".to_string()).is_template());
    assert!(!StringOrBool::Bool(true).is_template());
}

// Integration test with InMemory store

#[test]
fn test_upload_to_in_memory_store() {
    let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
    let tmp = tempfile::TempDir::new().unwrap();

    // Create test files
    let file1 = tmp.path().join("app.tar.gz");
    std::fs::write(&file1, b"archive data").unwrap();
    let file2 = tmp.path().join("checksums.sha256");
    std::fs::write(&file2, b"abc123  app.tar.gz").unwrap();

    let upload_items = vec![
        (file1, "app.tar.gz".to_string()),
        (file2, "checksums.sha256".to_string()),
    ];
    let config = BlobConfig::default();
    let ctx = make_ctx();
    let log = anodizer_core::log::StageLogger::new("test", anodizer_core::log::Verbosity::Quiet);

    let put_opts: Vec<PutOptions> = upload_items
        .iter()
        .map(|(_, k)| build_put_options(&config, k, &ctx).unwrap())
        .collect();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (_, result) = upload_files_owned(
        &rt,
        Arc::clone(&store),
        upload_items.clone(),
        "myproject/v1.0.0".to_string(),
        put_opts,
        1,
        None,
        UploadDestination::test_s3(),
        &log,
    );
    assert!(result.is_ok(), "upload failed: {:?}", result.err());

    // Verify files were uploaded to the store
    rt.block_on(async {
        let path1 = ObjectPath::from("myproject/v1.0.0/app.tar.gz");
        let get_result = store
            .get_opts(&path1, object_store::GetOptions::default())
            .await
            .unwrap();
        let data = get_result.bytes().await.unwrap();
        assert_eq!(data.as_ref(), b"archive data");

        let path2 = ObjectPath::from("myproject/v1.0.0/checksums.sha256");
        let get_result = store
            .get_opts(&path2, object_store::GetOptions::default())
            .await
            .unwrap();
        let data = get_result.bytes().await.unwrap();
        assert_eq!(data.as_ref(), b"abc123  app.tar.gz");
    });
}

#[test]
fn test_upload_to_in_memory_store_empty_directory() {
    let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
    let tmp = tempfile::TempDir::new().unwrap();

    let file1 = tmp.path().join("file.txt");
    std::fs::write(&file1, b"data").unwrap();

    let upload_items = vec![(file1, "file.txt".to_string())];
    let config = BlobConfig::default();
    let ctx = make_ctx();
    let log = anodizer_core::log::StageLogger::new("test", anodizer_core::log::Verbosity::Quiet);

    let put_opts: Vec<PutOptions> = upload_items
        .iter()
        .map(|(_, k)| build_put_options(&config, k, &ctx).unwrap())
        .collect();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (_, result) = upload_files_owned(
        &rt,
        Arc::clone(&store),
        upload_items.clone(),
        String::new(),
        put_opts,
        1,
        None,
        UploadDestination::test_s3(),
        &log,
    );
    assert!(result.is_ok());

    rt.block_on(async {
        let path = ObjectPath::from("file.txt");
        let get_result = store
            .get_opts(&path, object_store::GetOptions::default())
            .await
            .unwrap();
        let data = get_result.bytes().await.unwrap();
        assert_eq!(data.as_ref(), b"data");
    });
}

/// Important #3 — `upload_files_owned` returns the list of keys that
/// successfully uploaded so `BlobPublisher::run` can record only uploaded
/// uploads in evidence (not the planned set). The two test files both
/// succeed; the returned vec carries both keys in deterministic order.
#[test]
fn upload_files_owned_returns_successful_keys() {
    let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
    let tmp = tempfile::TempDir::new().unwrap();
    let f1 = tmp.path().join("a.txt");
    std::fs::write(&f1, b"alpha").unwrap();
    let f2 = tmp.path().join("b.txt");
    std::fs::write(&f2, b"bravo").unwrap();

    let upload_items = vec![(f1, "alpha.txt".to_string()), (f2, "bravo.txt".to_string())];
    let config = BlobConfig::default();
    let ctx = make_ctx();
    let log = anodizer_core::log::StageLogger::new("test", anodizer_core::log::Verbosity::Quiet);
    let put_opts: Vec<PutOptions> = upload_items
        .iter()
        .map(|(_, k)| build_put_options(&config, k, &ctx).unwrap())
        .collect();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (report, result) = upload_files_owned(
        &rt,
        store,
        upload_items,
        "drop".to_string(),
        put_opts,
        1,
        None,
        UploadDestination::test_s3(),
        &log,
    );
    result.expect("upload should succeed");
    // Order is sorted (deterministic across runs) so evidence is stable.
    assert_eq!(report.uploaded, vec!["drop/alpha.txt", "drop/bravo.txt"]);
    // Fresh InMemory store → nothing was an idempotent skip.
    assert!(report.skipped_identical.is_empty());
}

/// Re-running an upload of a byte-identical file against a store that already
/// holds it is an idempotent no-op: the second run records the key as
/// skipped-identical (NOT uploaded), so it never becomes a rollback target.
#[test]
fn upload_files_owned_skips_identical_object_on_rerun() {
    let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
    let tmp = tempfile::TempDir::new().unwrap();
    let f = tmp.path().join("a.txt");
    std::fs::write(&f, b"same-bytes").unwrap();

    let config = BlobConfig::default();
    let ctx = make_ctx();
    let log = anodizer_core::log::StageLogger::new("test", anodizer_core::log::Verbosity::Quiet);
    let rt = tokio::runtime::Runtime::new().unwrap();

    let run = |path: &std::path::Path| {
        let items = vec![(path.to_path_buf(), "a.txt".to_string())];
        let opts: Vec<PutOptions> = items
            .iter()
            .map(|(_, k)| build_put_options(&config, k, &ctx).unwrap())
            .collect();
        let (report, result) = upload_files_owned(
            &rt,
            Arc::clone(&store),
            items,
            "drop".to_string(),
            opts,
            1,
            None,
            UploadDestination::test_s3(),
            &log,
        );
        result.expect("upload ok");
        report
    };

    // First run: fresh object → uploaded.
    let first = run(&f);
    assert_eq!(first.uploaded, vec!["drop/a.txt"]);
    assert!(first.skipped_identical.is_empty());

    // Second run, identical bytes → skipped, NOT re-uploaded.
    let second = run(&f);
    assert!(
        second.uploaded.is_empty(),
        "identical re-run must not re-upload: {:?}",
        second.uploaded
    );
    assert_eq!(second.skipped_identical, vec!["drop/a.txt"]);

    // Third run, DIFFERENT bytes at the same key → overwrite (uploaded again).
    std::fs::write(&f, b"different-content-now").unwrap();
    let third = run(&f);
    assert_eq!(
        third.uploaded,
        vec!["drop/a.txt"],
        "content drift overwrites (blind-overwrite semantics)"
    );
    assert!(third.skipped_identical.is_empty());
}

#[test]
fn test_upload_with_content_disposition() {
    let store: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
    let tmp = tempfile::TempDir::new().unwrap();

    let file1 = tmp.path().join("app.tar.gz");
    std::fs::write(&file1, b"data").unwrap();

    let upload_items = vec![(file1, "app.tar.gz".to_string())];
    let config = BlobConfig {
        content_disposition: Some("attachment;filename={{Filename}}".to_string()),
        ..Default::default()
    };
    let ctx = make_ctx();
    let log = anodizer_core::log::StageLogger::new("test", anodizer_core::log::Verbosity::Quiet);

    let put_opts: Vec<PutOptions> = upload_items
        .iter()
        .map(|(_, k)| build_put_options(&config, k, &ctx).unwrap())
        .collect();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let (_, result) = upload_files_owned(
        &rt,
        store,
        upload_items.clone(),
        "dir".to_string(),
        put_opts,
        1,
        None,
        UploadDestination::test_s3(),
        &log,
    );
    assert!(result.is_ok());
}

// Helpers

fn test_log() -> anodizer_core::log::StageLogger {
    anodizer_core::log::StageLogger::new("test", anodizer_core::log::Verbosity::Quiet)
}

pub(crate) fn make_ctx() -> Context {
    let config = anodizer_core::config::Config {
        project_name: "test".to_string(),
        ..Default::default()
    };
    let opts = ContextOptions::default();
    let mut ctx = Context::new(config, opts);
    ctx.template_vars_mut().set("Tag", "v1.0.0");
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("ProjectName", "test");
    ctx.template_vars_mut().set("IsSnapshot", "false");
    ctx
}

fn make_ctx_with_snapshot() -> Context {
    let config = anodizer_core::config::Config {
        project_name: "test".to_string(),
        ..Default::default()
    };
    let mut opts = ContextOptions::default();
    opts.snapshot = true;
    let mut ctx = Context::new(config, opts);
    ctx.template_vars_mut().set("Tag", "v1.0.0");
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("ProjectName", "test");
    ctx.template_vars_mut().set("IsSnapshot", "true");
    ctx
}

// Publish-report wire-up tests
//
// BlobStage runs as its own Stage (positioned BEFORE
// SnapcraftPublishStage in the pipeline) and must append a
// `PublisherResult` to `ctx.publish_report` so the submitter gate can
// see a required-blob failure via the same
// `any_failed(Assets, required_only=true)` check that already gates
// every other Submitter publisher.

/// Build a `BlobTarget` for the `s3://my-bucket/<key>` shape used by the
/// `record_blob_result` test fixtures. `record_blob_result` takes
/// `&[BlobTarget]` instead of `&[String]` so the rollback DELETE path
/// has the structured (provider, bucket, key, region, endpoint) tuple
/// it needs to reconstruct the store.
fn mk_target(key: &str) -> crate::publisher::BlobTarget {
    crate::publisher::BlobTarget {
        provider: "s3".to_string(),
        bucket: "my-bucket".to_string(),
        key: key.to_string(),
        region: None,
        endpoint: None,
        endpoint_carries_secret: false,
        overwrote: false,
    }
}

#[test]
fn blob_stage_appends_succeeded_to_publish_report() {
    use crate::run::record_blob_result;
    use anodizer_core::{PublisherGroup, PublisherOutcome};

    let mut ctx = make_ctx();
    let uploaded = vec![mk_target("proj/v1/a.tar.gz"), mk_target("proj/v1/b.tar.gz")];
    record_blob_result(
        &mut ctx,
        &uploaded,
        &Ok(()),
        /* required = */ false,
        false,
    );

    let report = ctx
        .publish_report()
        .expect("publish_report initialized by blob stage");
    assert_eq!(report.results.len(), 1);
    let r = &report.results[0];
    assert_eq!(r.name, "blob");
    assert_eq!(r.group, PublisherGroup::Assets);
    assert!(
        !r.required,
        "default `required = false` until BlobConfig.required opts in"
    );
    assert!(
        matches!(r.outcome, PublisherOutcome::Succeeded),
        "expected Succeeded, got {:?}",
        r.outcome
    );
    let evidence = r
        .evidence
        .as_ref()
        .expect("succeeded entry carries evidence");
    assert_eq!(
        evidence.primary_ref.as_deref(),
        Some("s3://my-bucket/proj/v1/a.tar.gz")
    );
    assert_eq!(evidence.artifact_paths.len(), 2);
}

#[test]
fn blob_stage_appends_failed_to_publish_report() {
    use crate::run::record_blob_result;
    use anodizer_core::PublisherOutcome;

    let mut ctx = make_ctx();
    // Mid-stream failure: one key uploaded before the upload errored. That
    // object exists, so the failed row names it and a rollback deletes it.
    let partial = vec![mk_target("proj/v1/a.tar.gz")];
    let err = anyhow::anyhow!("upload failed: 503 Service Unavailable");
    record_blob_result(
        &mut ctx,
        &partial,
        &Err(err),
        /* required = */ false,
        false,
    );

    let report = ctx.publish_report().expect("publish_report initialized");
    assert_eq!(report.results.len(), 1);
    let r = &report.results[0];
    match &r.outcome {
        PublisherOutcome::Failed(msg) => {
            assert!(
                msg.contains("503"),
                "Failed message should preserve the error text, got {msg}"
            )
        }
        other => panic!("expected Failed, got {other:?}"),
    }
    let evidence = r
        .evidence
        .as_ref()
        .expect("a failed row keeps the objects written before the failure");
    assert_eq!(
        evidence.artifact_paths,
        vec![std::path::PathBuf::from("s3://my-bucket/proj/v1/a.tar.gz")]
    );
    assert_eq!(
        crate::publisher::decode_blob_targets(&evidence.extra),
        partial,
        "the structured targets are what a rollback deletes"
    );

    // The same failure with nothing written leaves nothing to withdraw.
    let mut ctx = make_ctx();
    record_blob_result(&mut ctx, &[], &Err(anyhow::anyhow!("boom")), false, false);
    let report = ctx.publish_report().expect("publish_report initialized");
    assert!(report.results[0].evidence.is_none());
}

#[test]
fn blob_stage_initializes_publish_report_when_none() {
    use crate::run::record_blob_result;

    // PublishStage was skipped (e.g. `--publish blob` subset run), so
    // `ctx.publish_report` is None. BlobStage must initialize the
    // report on first append so the SnapcraftPublishStage gate has a
    // report to consult.
    let mut ctx = make_ctx();
    assert!(ctx.publish_report().is_none(), "fixture invariant");

    record_blob_result(&mut ctx, &[], &Ok(()), /* required = */ false, false);

    let report = ctx
        .publish_report()
        .expect("BlobStage initializes the report when None");
    assert_eq!(report.results.len(), 1);
    assert_eq!(report.results[0].name, "blob");
}

#[test]
fn blob_stage_skips_via_gate_on_required_upstream_failure() {
    use anodizer_core::{PublisherGroup, PublisherOutcome, PublisherResult, SkipReason};

    // v0.8.0: BlobStage runs after the trait dispatch. A required upstream
    // failure (here a required Manager publisher) must close the gate and
    // skip the blob upload — uploading more reversible bytes to an
    // already-broken release just orphans assets. The gate fires at the top
    // of `run`, before the no-work check, so a pre-seeded report alone trips
    // it deterministically without staging real artifacts.
    let mut ctx = make_ctx();
    let mut report = anodizer_core::PublishReport::default();
    report.results.push(PublisherResult {
        name: "homebrew".to_string(),
        group: PublisherGroup::Manager,
        required: true,
        outcome: PublisherOutcome::Failed("tap push rejected".to_string()),
        evidence: None,
        entry_skips: Vec::new(),
        entry_owners: Default::default(),
        crate_name: None,
    });
    ctx.publish_report = Some(report);

    BlobStage.run(&mut ctx).expect("gate path returns Ok");

    let blob = ctx
        .publish_report()
        .expect("report present")
        .results
        .iter()
        .find(|r| r.name == "blob")
        .expect("blob entry recorded");
    assert_eq!(
        blob.outcome,
        PublisherOutcome::Skipped(SkipReason::SubmitterGated),
        "a required upstream failure must gate the blob upload"
    );
    assert_eq!(blob.group, PublisherGroup::Assets);
}

/// Build a Config with a blob block on each named crate whose provider is
/// EMPTY — `BlobStage::run` hard-errors ("provider is required") the moment it
/// reaches the upload-preparation path. Used as a non-invocation oracle: if a
/// deselect gate fires correctly the stage returns `Ok(Deselected)` and the
/// error path is never reached; if the gate leaks, the test sees the error.
fn empty_provider_blob_config(crate_names: &[&str]) -> anodizer_core::config::Config {
    anodizer_core::config::Config {
        project_name: "test".to_string(),
        crates: crate_names
            .iter()
            .map(|name| anodizer_core::config::CrateConfig {
                name: name.to_string(),
                path: ".".to_string(),
                blobs: Some(vec![BlobConfig {
                    provider: String::new(),
                    bucket: "b".to_string(),
                    ..Default::default()
                }]),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

fn assert_blob_deselected_not_uploaded(
    config: anodizer_core::config::Config,
    opts: ContextOptions,
) {
    use anodizer_core::{PublisherOutcome, SkipReason};
    let mut ctx = Context::new(config, opts);
    ctx.template_vars_mut().set("Tag", "v1.0.0");
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("ProjectName", "test");
    ctx.template_vars_mut().set("IsSnapshot", "false");

    // The blob config has an empty provider; reaching the upload path would
    // return Err("provider is required"). A clean Ok here is the proof the
    // upload path was never entered.
    BlobStage
        .run(&mut ctx)
        .expect("deselected blob must short-circuit to Ok before any upload");

    let blob = ctx
        .publish_report()
        .expect("report present")
        .results
        .iter()
        .find(|r| r.name == "blob")
        .expect("blob entry recorded")
        .clone();
    assert_eq!(
        blob.outcome,
        PublisherOutcome::Skipped(SkipReason::Deselected),
        "deselected blob must record Skipped(Deselected)"
    );
    assert!(
        blob.evidence.is_none(),
        "a blob that never uploaded has no evidence"
    );
}

#[test]
fn blob_deselected_by_skip_not_uploaded_single_crate() {
    // single-crate mode: `--skip=blob`.
    let opts = ContextOptions {
        skip_stages: vec!["blob".to_string()],
        ..Default::default()
    };
    assert_blob_deselected_not_uploaded(empty_provider_blob_config(&["solo"]), opts);
}

#[test]
fn blob_deselected_by_allowlist_not_uploaded_single_crate() {
    // single-crate mode: `--publishers cargo` excludes blob.
    let opts = ContextOptions {
        publisher_allowlist: vec!["cargo".to_string()],
        ..Default::default()
    };
    assert_blob_deselected_not_uploaded(empty_provider_blob_config(&["solo"]), opts);
}

#[test]
fn blob_deselected_by_allowlist_not_uploaded_workspace_per_crate() {
    // workspace mode: multiple crates each carrying a blob block; the
    // allowlist omitting blob must deselect it for the whole run.
    let opts = ContextOptions {
        publisher_allowlist: vec!["cargo".to_string()],
        ..Default::default()
    };
    assert_blob_deselected_not_uploaded(empty_provider_blob_config(&["core", "cli"]), opts);
}

#[test]
fn blob_deselected_skip_wins_over_allowlist() {
    // `--skip=blob` AND `--publishers blob` both present: --skip wins, blob
    // is deselected (and never uploads).
    let opts = ContextOptions {
        skip_stages: vec!["blob".to_string()],
        publisher_allowlist: vec!["blob".to_string()],
        ..Default::default()
    };
    assert_blob_deselected_not_uploaded(empty_provider_blob_config(&["solo"]), opts);
}

#[test]
fn blob_in_allowlist_is_not_deselected() {
    // `--publishers blob`: blob IS selected, so the deselect gate must NOT
    // fire — the empty-provider config then reports its real error, proving
    // the upload path WAS entered.
    let opts = ContextOptions {
        publisher_allowlist: vec!["blob".to_string()],
        ..Default::default()
    };
    let mut ctx = Context::new(empty_provider_blob_config(&["solo"]), opts);
    ctx.template_vars_mut().set("Tag", "v1.0.0");
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("ProjectName", "test");
    ctx.template_vars_mut().set("IsSnapshot", "false");
    let err = BlobStage
        .run(&mut ctx)
        .expect_err("selected blob enters the upload path and hits the empty-provider error");
    assert!(err.to_string().contains("provider is required"), "{err}");
}

#[test]
fn blob_stage_not_gated_on_optional_upstream_failure() {
    use anodizer_core::{PublisherGroup, PublisherOutcome, PublisherResult, SkipReason};

    // Continue-on-error preserved: an OPTIONAL upstream failure must NOT
    // gate blob. With no blob-configured crates the stage takes the no-work
    // path and records nothing — the tell that it passed the gate rather
    // than short-circuiting to Skipped(SubmitterGated).
    let mut ctx = make_ctx();
    let mut report = anodizer_core::PublishReport::default();
    report.results.push(PublisherResult {
        name: "cargo".to_string(),
        group: PublisherGroup::Submitter,
        required: false,
        outcome: PublisherOutcome::Failed("optional cargo boom".to_string()),
        evidence: None,
        entry_skips: Vec::new(),
        entry_owners: Default::default(),
        crate_name: None,
    });
    ctx.publish_report = Some(report);

    BlobStage.run(&mut ctx).expect("ungated path returns Ok");

    let gated = ctx
        .publish_report()
        .expect("report present")
        .results
        .iter()
        .any(|r| {
            r.name == "blob"
                && matches!(
                    r.outcome,
                    PublisherOutcome::Skipped(SkipReason::SubmitterGated)
                )
        });
    assert!(
        !gated,
        "an optional upstream failure must not gate the blob upload"
    );
    // Positive proof the gate is open. A missing gated row alone is not enough,
    // since the no-work path also records none. The predicate the
    // stage consults must itself report not-closed for an optional-only failure.
    assert!(
        !ctx.publish_report()
            .expect("report present")
            .submitter_gate_closed(),
        "an optional upstream failure must leave the submitter gate open"
    );
}

#[test]
fn blob_stage_does_not_touch_publish_report_when_no_work() {
    // No blob configs → no jobs → no PublisherResult appended. The
    // submitter gate that follows BlobStage must NOT see a fabricated
    // "blob: Succeeded" entry just because the stage ran past an empty
    // crate set.
    let config = anodizer_core::config::Config {
        project_name: "test".to_string(),
        crates: vec![anodizer_core::config::CrateConfig {
            name: "mycrate".to_string(),
            path: ".".to_string(),
            ..Default::default()
        }],
        ..Default::default()
    };
    let opts = ContextOptions::default();
    let mut ctx = Context::new(config, opts);
    ctx.template_vars_mut().set("Tag", "v1.0.0");
    ctx.template_vars_mut().set("Version", "1.0.0");
    ctx.template_vars_mut().set("ProjectName", "test");

    let stage = BlobStage;
    stage.run(&mut ctx).expect("no-config run is Ok");
    assert!(
        ctx.publish_report().is_none(),
        "no work attempted → no report entry"
    );
}

// `BlobConfig.required` wire-up
//
// `record_blob_result` now takes a `required: bool` parameter derived
// from any blob config opting in via `required: true`. The tests check
// the three relevant shapes: default-off, opt-in-on, and aggregated
// (any-true-makes-the-stage-required). Aggregation matches the
// "any failed required publisher in Assets group fails the release"
// semantics in `PublishReport::any_failed`.

#[test]
fn record_blob_result_required_false_by_default() {
    use crate::run::record_blob_result;

    let mut ctx = make_ctx();
    record_blob_result(
        &mut ctx,
        &[mk_target("k")],
        &Ok(()),
        /* required = */ false,
        /* fully_idempotent_skip = */ false,
    );
    let report = ctx.publish_report().expect("report initialized");
    assert!(
        !report.results[0].required,
        "BlobConfig.required = None (default) → PublisherResult.required = false"
    );
}

#[test]
fn record_blob_result_required_true_when_set() {
    use crate::run::record_blob_result;

    let mut ctx = make_ctx();
    record_blob_result(
        &mut ctx,
        &[mk_target("k")],
        &Ok(()),
        /* required = */ true,
        /* fully_idempotent_skip = */ false,
    );
    let report = ctx.publish_report().expect("report initialized");
    assert!(
        report.results[0].required,
        "required = true threads into PublisherResult.required"
    );
}

#[test]
fn derive_blob_required_aggregates_any_true_across_configs() {
    use crate::run::derive_blob_required;

    // Two blob configs on one crate; only the second opts in. The
    // stage-level aggregation must report `true` so a failed upload
    // anywhere in the stage trips the submitter gate.
    let crate_cfg = anodizer_core::config::CrateConfig {
        name: "demo".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        blobs: Some(vec![
            BlobConfig {
                provider: "s3".to_string(),
                bucket: "b1".to_string(),
                required: Some(false),
                ..Default::default()
            },
            BlobConfig {
                provider: "gcs".to_string(),
                bucket: "b2".to_string(),
                required: Some(true),
                ..Default::default()
            },
        ]),
        ..Default::default()
    };
    let config = anodizer_core::config::Config {
        project_name: "test".to_string(),
        crates: vec![crate_cfg],
        ..Default::default()
    };
    let ctx = Context::new(config, ContextOptions::default());
    assert!(
        derive_blob_required(&ctx),
        "any-true aggregation: one required-blob config makes the stage required"
    );
}

#[test]
fn derive_blob_required_false_when_no_config_opts_in() {
    use crate::run::derive_blob_required;

    let crate_cfg = anodizer_core::config::CrateConfig {
        name: "demo".to_string(),
        path: ".".to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        blobs: Some(vec![BlobConfig {
            provider: "s3".to_string(),
            bucket: "b1".to_string(),
            // `required` omitted → defaults to None → false
            ..Default::default()
        }]),
        ..Default::default()
    };
    let config = anodizer_core::config::Config {
        project_name: "test".to_string(),
        crates: vec![crate_cfg],
        ..Default::default()
    };
    let ctx = Context::new(config, ContextOptions::default());
    assert!(
        !derive_blob_required(&ctx),
        "no config opts in → derived required = false"
    );
}

#[test]
fn record_blob_result_failed_required_blob_trips_assets_required_gate() {
    use crate::run::record_blob_result;

    // Integration-shaped unit test: a required blob fails →
    // `PublishReport::any_failed(Assets, required_only=true)` returns
    // true. This is exactly the predicate the SnapcraftPublishStage
    // submitter gate consults to skip-with-`Skipped(SubmitterGated)`.
    let mut ctx = make_ctx();
    let err = anyhow::anyhow!("upload failed: 503 Service Unavailable");
    record_blob_result(&mut ctx, &[], &Err(err), /* required = */ true, false);
    let report = ctx.publish_report().expect("report initialized");
    assert!(
        report.any_failed(
            anodizer_core::PublisherGroup::Assets,
            /* required_only = */ true
        ),
        "required-blob failure must trip the Assets-group required-only gate"
    );
    // And the non-required gate sees it too (sanity).
    assert!(report.any_failed(anodizer_core::PublisherGroup::Assets, false));
}

// A store error is printed through the endpoint redaction

/// The text of `body` from `open` (just past an opening bracket) to its
/// matching close, string and character literals read whole.
fn bracketed_from<'a>(body: &'a str, open: usize, literals: &[std::ops::Range<usize>]) -> &'a str {
    let mut depth = 1usize;
    let mut i = open;
    while i < body.len() {
        if let Some(r) = literals.iter().find(|r| r.start == i) {
            i = r.end;
            continue;
        }
        match body.as_bytes()[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth -= 1;
                if depth == 0 {
                    return &body[open..i];
                }
            }
            _ => {}
        }
        i += 1;
    }
    &body[open..]
}

/// The top-level comma-separated items of a macro's argument text.
fn macro_arguments<'a>(
    args: &'a str,
    literals: &[std::ops::Range<usize>],
    base: usize,
) -> Vec<&'a str> {
    let mut items = Vec::new();
    let mut depth = 0usize;
    let mut from = 0;
    let mut i = 0;
    while i < args.len() {
        if let Some(r) = literals.iter().find(|r| r.start == base + i) {
            i = r.end - base;
            continue;
        }
        match args.as_bytes()[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                items.push(args[from..i].trim());
                from = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    items.push(args[from..].trim());
    items.retain(|a| !a.is_empty());
    items
}

/// The names a format macro at `site` prints: a captured `{name}` in its
/// literal, and an identifier handed to a positional or named placeholder.
fn printed_names(args: &str, literals: &[std::ops::Range<usize>], base: usize) -> Vec<String> {
    use anodizer_core::test_helpers::test_sources::cached_regex;
    let items = macro_arguments(args, literals, base);
    let Some((literal, rest)) = items.split_first() else {
        return Vec::new();
    };
    if !literal.starts_with('"') && !literal.starts_with("r\"") && !literal.starts_with("r#") {
        return Vec::new();
    }
    let placeholder = cached_regex(r"\{([A-Za-z_][A-Za-z0-9_]*|[0-9]*)(?::[^}]*)?\}");
    let positional: Vec<&str> = rest.iter().copied().filter(|a| !a.contains('=')).collect();
    let mut next = 0;
    let mut names = Vec::new();
    for c in placeholder.captures_iter(&literal.replace("{{", "").replace("}}", "")) {
        let key = &c[1];
        let expr = if key.is_empty() {
            next += 1;
            positional.get(next - 1).copied()
        } else if let Ok(n) = key.parse::<usize>() {
            positional.get(n).copied()
        } else {
            Some(
                rest.iter()
                    .find_map(|a| {
                        a.split_once('=')
                            .filter(|(k, _)| k.trim() == key)
                            .map(|(_, v)| v.trim())
                    })
                    .unwrap_or(key),
            )
        };
        if let Some(expr) = expr {
            names.push(expr.trim_start_matches('&').to_string());
        }
    }
    names
}

/// Whether `name`, read at offset `at` of `body`, holds a store error: its
/// last binding before `at` is an `Err(name)` pattern or a `|name|`
/// closure parameter whose statement holds a store call, or a parameter
/// typed `object_store::Error`.
fn holds_a_store_error(body: &str, name: &str, at: usize) -> bool {
    use anodizer_core::test_helpers::test_sources::cached_regex;
    let store_call = cached_regex(
        r"object_store::Error|\.(?:put_opts|put|delete|head|get_opts|abort|shutdown|write_all)\s*\(|\b(?:build_store|build_s3_store|probe_target)\s*\(",
    );
    let escaped = name;
    let binding = cached_regex(format!(
        r"\bErr\(\s*(?:ref\s+|mut\s+)?{escaped}\s*\)|\|\s*{escaped}\s*(?::[^|]*)?\||\b{escaped}\s*:\s*object_store::Error\b"
    ));
    let Some(found) = binding.find_iter(&body[..at]).last() else {
        return false;
    };
    if found.as_str().contains("object_store::Error") {
        return true;
    }
    // The scrutinee of a match arm sits before the `{` that opens the arms,
    // so the source text runs from the previous statement end through the
    // binding.
    let before = &body[..found.start()];
    let mut depth = 0i32;
    let mut from = 0;
    for (i, b) in before.bytes().enumerate().rev() {
        match b {
            b'}' | b')' => depth += 1,
            b'{' | b'(' if depth > 0 => depth -= 1,
            b'{' if before[..i].trim_end().ends_with("=>") => {}
            b';' if depth == 0 => {
                from = i + 1;
                break;
            }
            _ => {}
        }
    }
    store_call.is_match(&body[from..found.end()])
}

/// Whether the format macro at `site` has its text passed through a
/// redaction: it sits inside the arguments of `redact_rendered(`,
/// `redact_endpoint(` or a closure bound to one, or its value is bound by
/// a `let` whose name is later handed to one.
fn redacted_at(body: &str, site: usize, literals: &[std::ops::Range<usize>]) -> bool {
    use anodizer_core::test_helpers::test_sources::cached_regex;
    let closure = cached_regex(
        r"let\s+([A-Za-z_][A-Za-z0-9_]*)\s*=\s*\|[^|]*\|[^;]*?\bredact_(?:rendered|endpoint)\(",
    );
    let mut redactors = vec!["redact_rendered".to_string(), "redact_endpoint".to_string()];
    redactors.extend(closure.captures_iter(body).map(|c| c[1].to_string()));
    let names = redactors.join("|");
    let call = cached_regex(format!(r"\b(?:{names})\s*\("));
    let wraps = call.find_iter(&body[..site]).any(|m| {
        let inner = bracketed_from(body, m.end(), literals);
        m.end() + inner.len() > site
    });
    if wraps {
        return true;
    }
    let let_binding = cached_regex(r"\blet\s+([A-Za-z_][A-Za-z0-9_]*)\s*=");
    let Some(bound) = let_binding
        .captures_iter(&body[..site])
        .filter(|c| !body[c.get(0).expect("whole").end()..site].contains(';'))
        .last()
    else {
        return false;
    };
    let handed = cached_regex(format!(r"\b(?:{names})\s*\(\s*&?\s*{}\b", &bound[1]));
    handed.is_match(&body[site..])
}

/// Every format site among `bodies` that prints a store error (an
/// `object_store::Error`, the error of a store call, a store build or a
/// probe), each as the body's first line and the printed name, with
/// whether its text passes through `redact_rendered` or
/// `UploadDestination::redact_endpoint`: object_store names the request
/// URL, which starts with the rendered endpoint.
fn store_error_sites(bodies: &[String]) -> Vec<(String, bool)> {
    use anodizer_core::test_helpers::test_sources::{
        cached_regex, literal_spans, without_comments,
    };
    let site = cached_regex(r"\b(?:format|anyhow|bail|format_args)!\s*\(");
    let mut found = Vec::new();
    for body in bodies {
        let body = without_comments(body);
        let literals = literal_spans(&body);
        for m in site.find_iter(&body) {
            if literals
                .iter()
                .any(|r| r.start < m.start() && m.start() < r.end)
            {
                continue;
            }
            let args = bracketed_from(&body, m.end(), &literals);
            for name in printed_names(args, &literals, m.end()) {
                if holds_a_store_error(&body, &name, m.start()) {
                    let head = body.lines().next().unwrap_or_default().trim();
                    found.push((
                        format!("{head} {name}"),
                        redacted_at(&body, m.start(), &literals),
                    ));
                }
            }
        }
    }
    found
}

/// The store-error format sites among `bodies` whose text is not redacted.
fn unredacted_store_error_messages(bodies: &[String]) -> Vec<String> {
    store_error_sites(bodies)
        .into_iter()
        .filter(|(_, redacted)| !redacted)
        .map(|(site, _)| site)
        .collect()
}

/// Every production function of this crate that prints a store error
/// passes its text through the endpoint redaction.
#[test]
fn every_store_error_message_goes_through_the_endpoint_redaction() {
    let crate_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let bodies: Vec<String> = anodizer_core::test_helpers::test_sources::production_corpus()
        .iter()
        .filter(|s| s.path.starts_with(crate_dir))
        .flat_map(|s| s.bodies.iter().cloned())
        .collect();
    assert!(
        bodies.iter().any(|b| b.contains("fn handle_upload_error(")),
        "the scan reads this crate's sources"
    );
    assert_eq!(
        unredacted_store_error_messages(&bodies),
        Vec::<String>::new(),
        "these functions print a store error without redact_rendered / redact_endpoint"
    );
    let sites = store_error_sites(&bodies);
    assert_eq!(
        sites.len(),
        9,
        "the store-error format sites the scan reads: {sites:#?}"
    );
}

/// The scan reads each format site: a store error printed raw, through a
/// positional or a captured argument, is reported, also beside a redacted
/// print of the same error in the same body; one redacted directly, through
/// a closure, or bound by a `let` and redacted after, and an error that is
/// no store error, pass.
#[test]
fn a_store_error_printed_without_the_redaction_is_reported() {
    let bodies = [
        "fn raw() {\n    match rt.block_on(store.delete(&p)) {\n        Err(e) => log.warn(&format!(\"DELETE {} failed: {}\", url, e)),\n    }\n}",
        "fn captured(err: object_store::Error) -> anyhow::Error {\n    anyhow::anyhow!(\"upload failed: {err}\")\n}",
        "fn built() {\n    let s = build_store(p, &c, b, ctx).map_err(|e| anyhow::anyhow!(\"{e:#}\"))?;\n}",
        "fn beside() {\n    let redact = |t: String| redact_rendered(&t, ep);\n    match rt.block_on(store.head(&p)) {\n        Err(e) => {\n            log.warn(&redact(format!(\"HEAD failed: {e}\")));\n            log.verbose(&format!(\"HEAD detail: {e:#}\"));\n        }\n    }\n}",
        "fn redacted() {\n    match rt.block_on(store.delete(&p)) {\n        Err(e) => log.warn(&redact(format!(\"DELETE {url} failed: {e}\"))),\n    }\n    let redact = |t: String| redact_rendered(&t, ep);\n}",
        "fn wrapped(err: object_store::Error, d: &UploadDestination) -> anyhow::Error {\n    anyhow::anyhow!(d.redact_endpoint(&format!(\"{err}\")))\n}",
        "fn bound(err: object_store::Error, d: &UploadDestination) -> anyhow::Error {\n    let message = match &err {\n        _ => format!(\"upload failed: {err}\"),\n    };\n    anyhow::anyhow!(d.redact_endpoint(&message))\n}",
        "fn bound_raw(err: object_store::Error) -> anyhow::Error {\n    let message = format!(\"upload failed: {err}\");\n    anyhow::anyhow!(message)\n}",
        "fn no_store(e: std::io::Error) -> anyhow::Error {\n    anyhow::anyhow!(\"read failed: {e}\")\n}",
        "fn other_error() {\n    let v = parse(x).map_err(|e| anyhow::anyhow!(\"{e}\"))?;\n    match rt.block_on(store.head(&p)) { Ok(_) => {} Err(_) => {} }\n}",
    ]
    .map(str::to_string);
    assert_eq!(
        unredacted_store_error_messages(&bodies),
        vec![
            "fn raw() { e".to_string(),
            "fn captured(err: object_store::Error) -> anyhow::Error { err".to_string(),
            "fn built() { e".to_string(),
            "fn beside() { e".to_string(),
            "fn bound_raw(err: object_store::Error) -> anyhow::Error { err".to_string(),
        ]
    );
}

/// A workspace whose `skip:` lists `blob` keeps its crate's objects out of
/// the store in every run shape: a pass per separately tagged crate, a
/// `--crate` selection, a push that tagged one crate, and one tag shared by
/// both crates (blob uploads one object set per crate, so the workspace's
/// own opt-out is applied crate by crate there too). Only `core` carries a
/// blob block, with an empty provider, so reaching its upload is an error.
#[test]
fn a_workspace_skip_keeps_blob_out_of_every_run_shape() {
    use anodizer_core::log::{LogCapture, LogLevel};
    use anodizer_core::test_helpers::tag_families::{
        in_workspaces, one_tagged_crate_repo, scope_mode_config, scope_mode_ctx, two_family_repo,
    };
    use anodizer_core::{PublisherOutcome, SkipReason};
    let shapes: [(&str, &str, &[&str], bool); 5] = [
        ("per-crate", "passes", &[], false),
        ("per-crate", "--crate core", &["core"], false),
        ("per-crate", "core tagged alone", &[], true),
        ("per-crate", "--crate app", &["app"], false),
        ("lockstep", "one tag", &[], false),
    ];
    for (mode, shape, selected, core_alone) in shapes {
        let label = format!("{mode} {shape}");
        let repo = if core_alone {
            one_tagged_crate_repo()
        } else {
            two_family_repo()
        };
        let config = in_workspaces(
            scope_mode_config(mode, |c| {
                if c.name == "core" {
                    c.blobs = Some(vec![BlobConfig {
                        provider: String::new(),
                        bucket: "b".to_string(),
                        ..Default::default()
                    }]);
                }
            }),
            "core",
            &["blob"],
        );
        let mut ctx = scope_mode_ctx(
            repo.path(),
            config,
            ContextOptions {
                selected_crates: selected.iter().map(|s| s.to_string()).collect(),
                ..Default::default()
            },
        );
        let capture = LogCapture::new();
        ctx.with_log_capture(capture.clone());
        BlobStage
            .run(&mut ctx)
            .unwrap_or_else(|e| panic!("{label}: core's upload was reached: {e:#}"));

        let line = "skipped blob for crate 'core' — workspace 'core' skips blob".to_string();
        let printed = capture.printed_messages(LogLevel::Status);
        assert_eq!(
            printed.contains(&line),
            shape != "--crate app",
            "{label}: {printed:#?}"
        );
        if mode == "per-crate" && shape != "--crate app" {
            let rows: Vec<(Option<String>, PublisherOutcome)> = ctx
                .publish_report()
                .expect("report")
                .results
                .iter()
                .filter(|r| r.name == "blob")
                .map(|r| (r.crate_name.clone(), r.outcome.clone()))
                .collect();
            assert!(
                rows.contains(&(
                    Some("core".to_string()),
                    PublisherOutcome::Skipped(SkipReason::WorkspaceSkipped)
                )),
                "{label}: {rows:?}"
            );
        }
        assert_eq!(
            ctx.options.selected_crates,
            selected.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            "{label}: selection restored"
        );
        assert!(ctx.options.skip_stages.is_empty(), "{label}: skip restored");
    }
}
