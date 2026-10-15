use super::*;
use crate::config::Config;

fn creating(cfg: IruConfig, t: IruInstallType) -> Result<(), String> {
    validate_iru(&cfg, true, Some(t))
}

/// Every rule, on create, with the companion field left unset so it counts
/// as empty or `false`.
#[test]
fn every_rule_on_create_reports_its_text() {
    let cases: Vec<(IruConfig, IruInstallType, &str)> = vec![
        (
            IruConfig::default(),
            IruInstallType::Zip,
            "install_type is zip, but unzip_location is not set",
        ),
        (
            IruConfig {
                unzip_location: Some("/Applications".into()),
                ..Default::default()
            },
            IruInstallType::Package,
            "unzip_location is set, but install_type is package instead of zip",
        ),
        (
            IruConfig {
                install_enforcement: Some(IruInstallEnforcement::ContinuouslyEnforce),
                ..Default::default()
            },
            IruInstallType::Package,
            "install_enforcement is continuously_enforce, but audit_script is not set",
        ),
        (
            IruConfig {
                audit_script: Some("exit 0".into()),
                ..Default::default()
            },
            IruInstallType::Package,
            "audit_script is set, but install_enforcement is install_once instead of continuously_enforce",
        ),
        (
            IruConfig {
                install_enforcement: Some(IruInstallEnforcement::NoEnforcement),
                ..Default::default()
            },
            IruInstallType::Package,
            "install_enforcement is no_enforcement, but show_in_self_service is not enabled",
        ),
        (
            IruConfig {
                self_service_recommended: Some(true),
                ..Default::default()
            },
            IruInstallType::Package,
            "self_service_recommended is enabled, but show_in_self_service is not enabled",
        ),
        (
            IruConfig {
                show_in_self_service: Some(true),
                ..Default::default()
            },
            IruInstallType::Package,
            "show_in_self_service is enabled, but self_service_category_id is not set",
        ),
        (
            IruConfig {
                self_service_category_id: Some("cat-1".into()),
                ..Default::default()
            },
            IruInstallType::Package,
            "self_service_category_id is set, but show_in_self_service is not enabled",
        ),
    ];
    for (cfg, t, want) in cases {
        assert_eq!(creating(cfg.clone(), t), Err(want.to_string()), "{cfg:?}");
    }
}

/// On update an unset companion field may already be set on the library
/// item, so only a conflict written in the config is reported.
#[test]
fn on_update_only_a_conflict_in_the_config_is_reported() {
    let passes = [
        IruConfig {
            install_enforcement: Some(IruInstallEnforcement::ContinuouslyEnforce),
            ..Default::default()
        },
        IruConfig {
            show_in_self_service: Some(true),
            ..Default::default()
        },
        IruConfig {
            self_service_recommended: Some(true),
            ..Default::default()
        },
        IruConfig {
            unzip_location: Some("/Applications".into()),
            ..Default::default()
        },
        IruConfig {
            audit_script: Some("exit 0".into()),
            ..Default::default()
        },
    ];
    for cfg in passes {
        assert_eq!(
            validate_iru(&cfg, false, cfg.install_type),
            Ok(()),
            "{cfg:?}"
        );
    }
    let fails = [
        (
            IruConfig {
                install_type: Some(IruInstallType::Zip),
                unzip_location: Some(String::new()),
                ..Default::default()
            },
            "install_type is zip, but unzip_location is not set",
        ),
        (
            IruConfig {
                show_in_self_service: Some(false),
                self_service_category_id: Some("cat".into()),
                ..Default::default()
            },
            "self_service_category_id is set, but show_in_self_service is not enabled",
        ),
        (
            IruConfig {
                install_enforcement: Some(IruInstallEnforcement::InstallOnce),
                audit_script: Some("exit 0".into()),
                ..Default::default()
            },
            "audit_script is set, but install_enforcement is install_once instead of continuously_enforce",
        ),
    ];
    for (cfg, want) in fails {
        assert_eq!(
            validate_iru(&cfg, false, cfg.install_type),
            Err(want.to_string()),
            "{cfg:?}"
        );
    }
}

#[test]
fn a_complete_self_service_zip_config_passes() {
    let cfg = IruConfig {
        unzip_location: Some("/Applications".into()),
        install_enforcement: Some(IruInstallEnforcement::NoEnforcement),
        show_in_self_service: Some(true),
        self_service_category_id: Some("cat".into()),
        self_service_recommended: Some(true),
        ..Default::default()
    };
    assert_eq!(creating(cfg, IruInstallType::Zip), Ok(()));
}

#[test]
fn the_install_type_is_read_from_the_extension_in_any_case() {
    assert_eq!(
        IruInstallType::from_file_name("App.PKG"),
        Some(IruInstallType::Package)
    );
    assert_eq!(
        IruInstallType::from_file_name("app.dmg"),
        Some(IruInstallType::Image)
    );
    assert_eq!(
        IruInstallType::from_file_name("app_darwin_arm64.zip"),
        Some(IruInstallType::Zip)
    );
    assert_eq!(IruInstallType::from_file_name("app.tar.gz"), None);
}

fn load(yaml: &str) -> Result<Config, String> {
    serde_yaml_ng::from_str::<Config>(yaml).map_err(|e| e.to_string())
}

#[test]
fn an_unknown_key_is_refused() {
    let err = load("project_name: x\niru:\n  url: https://a.api.kandji.io\n  bogus: 1\n")
        .expect_err("unknown key");
    assert!(err.contains("unknown field `bogus`"), "{err}");
}

#[test]
fn an_unknown_enum_value_is_refused_with_its_name() {
    let err = load("project_name: x\niru:\n  install_type: msi\n").expect_err("bad type");
    assert!(err.contains("invalid install_type: msi"), "{err}");
    let err = load("project_name: x\niru:\n  install_enforcement: always\n")
        .expect_err("bad enforcement");
    assert!(err.contains("invalid install_enforcement: always"), "{err}");
}

#[test]
fn the_disable_spelling_loads_as_skip_and_is_warned() {
    let yaml = "project_name: x\niru:\n  url: https://a.api.kandji.io\n  disable: true\n";
    let cfg = load(yaml).expect("loads");
    assert_eq!(cfg.iru.skip, Some(crate::config::StringOrBool::Bool(true)));
    let raw: serde_yaml_ng::Value = serde_yaml_ng::from_str(yaml).unwrap();
    let warnings = crate::config::legacy::legacy_disable_alias_warnings(&raw);
    assert!(
        warnings.iter().any(|w| w.contains("iru")),
        "the iru block's disable: is warned: {warnings:?}"
    );
}

#[test]
fn the_load_check_names_the_block_and_skips_an_unset_url() {
    let mut config = Config::default();
    config.iru.show_in_self_service = Some(true);
    assert!(validate_iru_config(&config).is_ok(), "no url, no check");
    config.iru.url = Some("https://a.api.kandji.io".into());
    config.iru.install_type = Some(IruInstallType::Package);
    let err = validate_iru_config(&config).expect_err("missing category");
    assert_eq!(
        err.to_string(),
        "iru: show_in_self_service is enabled, but self_service_category_id is not set"
    );
}

#[test]
fn the_load_check_waits_until_the_block_can_be_off_or_the_category_rendered() {
    use crate::config::StringOrBool;
    let mut config = Config::default();
    config.iru.url = Some("https://a.api.kandji.io".into());
    config.iru.install_type = Some(IruInstallType::Package);
    config.iru.show_in_self_service = Some(true);
    assert!(validate_iru_config(&config).is_err(), "checked when on");

    config.iru.skip = Some(StringOrBool::Bool(true));
    assert!(validate_iru_config(&config).is_ok(), "skip: true");
    config.iru.skip = Some(StringOrBool::String("{{ Env.OFF }}".into()));
    assert!(validate_iru_config(&config).is_ok(), "a skip template");
    config.iru.skip = Some(StringOrBool::Bool(false));
    assert!(validate_iru_config(&config).is_err(), "skip: false");

    config.iru.if_condition = Some("{{ Env.ON }}".into());
    assert!(validate_iru_config(&config).is_ok(), "an if gate");
    config.iru.if_condition = Some("  ".into());
    assert!(validate_iru_config(&config).is_err(), "a blank if runs");

    config.iru.self_service_category_id = Some("{{ Env.CATEGORY }}".into());
    config.iru.show_in_self_service = Some(false);
    assert!(
        validate_iru_config(&config).is_ok(),
        "a category template may render empty"
    );
}
