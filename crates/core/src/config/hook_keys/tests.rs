use super::*;

fn loaded(yaml: &str) -> Config {
    let mut config: Config = serde_yaml_ng::from_str(yaml).expect("the fixture loads");
    crate::defaults_merge::apply_defaults(&mut config);
    config
}

#[test]
fn a_list_names_each_entry_by_its_index() {
    let key = HookListKey::new("before.hooks");
    assert_eq!(key.entry(1), "before.hooks[1]");
    assert_eq!(key.timeout_key(1), "before.hooks[1].timeout");
}

#[test]
fn a_block_written_with_the_older_post_key_is_named_under_it() {
    let config = loaded("project_name: x\nbefore:\n  post: [a, b]\n");
    let block = config.before.as_ref().unwrap();
    assert_eq!(
        config.block_hook_key("before", block).timeout_key(1),
        "before.post[1].timeout"
    );
    let config = loaded("project_name: x\nbefore:\n  hooks: [a, b]\n");
    let block = config.before.as_ref().unwrap();
    assert_eq!(
        config.block_hook_key("before", block).timeout_key(1),
        "before.hooks[1].timeout"
    );
}

#[test]
fn a_crate_list_is_named_under_the_path_its_crate_was_loaded_at() {
    let single = loaded("project_name: x\ncrates:\n  - name: app\n    path: .\n");
    assert_eq!(
        single
            .crate_hook_list_key("app", "builds[0].hooks.pre")
            .timeout_key(1),
        "crates[0].builds[0].hooks.pre[1].timeout"
    );
    let lockstep = loaded(
        "project_name: x\ncrates:\n  - name: core\n    path: core\n  - name: cli\n    path: cli\n",
    );
    assert_eq!(
        lockstep
            .crate_hook_list_key("cli", "publish.on_error")
            .timeout_key(0),
        "crates[1].publish.on_error[0].timeout"
    );
    let per_crate = loaded(
        "project_name: x\nworkspaces:\n  - name: a\n    crates:\n      - name: core\n        path: core\n  - name: b\n    crates:\n      - name: cli\n        path: cli\n",
    );
    assert_eq!(
        per_crate
            .crate_hook_list_key("cli", "before.hooks")
            .timeout_key(2),
        "workspaces[1].crates[0].before.hooks[2].timeout"
    );
}

#[test]
fn an_entry_the_defaults_appended_is_named_where_it_was_written() {
    let config = loaded(
        "project_name: x\ndefaults:\n  publish:\n    on_error: [notify]\ncrates:\n  - name: app\n    path: .\n    publish:\n      on_error: [own, own2]\n",
    );
    let key = config.crate_hook_list_key("app", "publish.on_error");
    assert_eq!(key.timeout_key(1), "crates[0].publish.on_error[1].timeout");
    assert_eq!(key.timeout_key(2), "defaults.publish.on_error[0].timeout");

    let filled = loaded(
        "project_name: x\ndefaults:\n  builds:\n    hooks:\n      pre: [a, b]\ncrates:\n  - name: app\n    path: .\n    builds:\n      - binary: app\n",
    );
    assert_eq!(
        filled
            .crate_hook_list_key("app", "builds[0].hooks.pre")
            .timeout_key(1),
        "defaults.builds.hooks.pre[1].timeout"
    );
}

#[test]
fn a_block_a_workspace_overlay_put_in_place_is_named_under_the_workspace() {
    let mut config = loaded("project_name: x\n");
    config
        .hook_keys
        .record_top_level("before", "workspaces[1].before".to_string());
    assert_eq!(
        config.hook_list_key("before.hooks").timeout_key(0),
        "workspaces[1].before.hooks[0].timeout"
    );
    assert_eq!(
        config.hook_list_key("after.hooks").timeout_key(0),
        "after.hooks[0].timeout"
    );
}

#[test]
fn every_crate_hook_list_is_enumerated() {
    let config = loaded(
        r#"
project_name: x
crates:
  - name: app
    path: .
    before: { hooks: [a] }
    after: { hooks: [a] }
    before_publish: { hooks: [a] }
    builds:
      - binary: app
        hooks: { pre: [a], post: [a] }
    universal_binaries:
      - hooks: { pre: [a], post: [a] }
    archives:
      - hooks: { before: [a], after: [a] }
    msis:
      - wxs: app.wxs
        hooks: { pre: [a], post: [a] }
    dockers_v2:
      - images: [x]
        hooks: { pre: [a], post: [a] }
    publish:
      on_error: [a]
      on_rollback: [a]
"#,
    );
    let paths: Vec<String> = config.crates[0]
        .hook_lists()
        .into_iter()
        .map(|l| l.path)
        .collect();
    assert_eq!(
        paths,
        [
            "before.hooks",
            "after.hooks",
            "before_publish.hooks",
            "builds[0].hooks.pre",
            "builds[0].hooks.post",
            "universal_binaries[0].hooks.pre",
            "universal_binaries[0].hooks.post",
            "archives[0].hooks.before",
            "archives[0].hooks.after",
            "msis[0].hooks.pre",
            "msis[0].hooks.post",
            "dockers_v2[0].hooks.pre",
            "dockers_v2[0].hooks.post",
            "publish.on_error",
            "publish.on_rollback",
        ]
    );
}
