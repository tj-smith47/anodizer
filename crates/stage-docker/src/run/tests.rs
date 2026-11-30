use std::collections::BTreeMap;

use anodizer_core::config::{Config, CrateConfig, DockerV2Config, HookEntry};
use anodizer_core::context::{Context, ContextOptions};
use anodizer_core::test_helpers::shell_script::HookShell;

use super::{PerConfigPostHook, run_docker_post_hooks};

fn post_hook(crate_name: &str, idx: usize, hooks: Vec<HookEntry>) -> PerConfigPostHook {
    PerConfigPostHook {
        idx,
        crate_name: crate_name.to_string(),
        hooks,
        images_json: serde_json::json!([]),
        dockerfile_path: "Dockerfile".to_string(),
        staging_dir: std::path::PathBuf::from("."),
        base_image_name: String::new(),
        base_image_digest: String::new(),
    }
}

fn two_crate_ctx() -> Context {
    let crate_named = |name: &str| CrateConfig {
        name: name.to_string(),
        tag_template: Some("v{{ .Version }}".to_string()),
        dockers_v2: Some(vec![DockerV2Config::default(), DockerV2Config::default()]),
        ..Default::default()
    };
    let config = Config {
        crates: vec![crate_named("other"), crate_named("app")],
        ..Default::default()
    };
    Context::new(config, ContextOptions::default())
}

/// A docker post-hook killed at its limit names the key of its own entry,
/// with the crate's index, as the config check does.
#[cfg(unix)]
#[test]
fn a_docker_post_hook_past_its_timeout_names_its_full_key() {
    if !anodizer_core::run::ToolLimit::bounds_a_terminal_prompt() {
        eprintln!("skipped: anodizer holds the terminal foreground, where a hook runs unlimited");
        return;
    }
    let tools = anodizer_core::test_helpers::fake_tool::FakeToolDir::new();
    tools.tool("slow-hook").sleeps(30).install();
    let slow = vec![HookEntry::Structured(
        anodizer_core::config::StructuredHook {
            cmd: anodizer_core::test_helpers::shell_script::HookShell::on_this_host()
                .path(&tools.tool_path("slow-hook")),
            timeout: Some(anodizer_core::config::HumanDuration(
                std::time::Duration::from_millis(300),
            )),
            ..Default::default()
        },
    )];
    let ctx = two_crate_ctx();
    let digests = BTreeMap::from([(("app".to_string(), 1), "sha256:b".to_string())]);
    let err = run_docker_post_hooks(
        &ctx,
        &ctx.logger("docker"),
        &[post_hook("app", 1, slow)],
        &digests,
    )
    .expect_err("the hook outlives its limit");
    let text = format!("{err:#}");
    assert!(
        text.contains("raise crates[1].dockers_v2[1].hooks.post[0].timeout if it needs longer"),
        "{text}"
    );
}

/// Two crates whose first `dockers_v2` entries share index 0 each read their
/// own image digest in their post-hook.
#[test]
fn each_crates_post_hook_reads_its_own_entrys_digest() {
    let tmp = tempfile::tempdir().unwrap();
    let shell = HookShell::on_this_host();
    let ctx = two_crate_ctx();
    let hooks: Vec<PerConfigPostHook> = ["other", "app"]
        .into_iter()
        .map(|name| {
            let out = tmp.path().join(format!("{name}.txt"));
            post_hook(
                name,
                0,
                vec![HookEntry::Simple(
                    shell.write_literal("{{ .Digest }}", &out),
                )],
            )
        })
        .collect();
    let digests = BTreeMap::from([
        (("other".to_string(), 0), "sha256:aaaa".to_string()),
        (("app".to_string(), 0), "sha256:bbbb".to_string()),
    ]);
    run_docker_post_hooks(&ctx, &ctx.logger("docker"), &hooks, &digests).unwrap();
    for (name, digest) in [("other", "sha256:aaaa"), ("app", "sha256:bbbb")] {
        let read = anodizer_core::test_helpers::shell_script::read_output(
            &tmp.path().join(format!("{name}.txt")),
        )
        .unwrap();
        assert_eq!(read.trim(), digest, "{name}");
    }
}
