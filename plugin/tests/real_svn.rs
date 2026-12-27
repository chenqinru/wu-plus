#![allow(
    clippy::disallowed_methods,
    reason = "Integration tests run real CLI processes on test threads and exercise stdin/stdout"
)]

use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use tempfile::TempDir;
use wu_plus_subversion_provider::{Cancellation, handle};

fn file_url(path: &Path) -> String {
    let prefix = if cfg!(windows) { "file:///" } else { "file://" };
    format!("{prefix}{}", encode_path(path.to_str().unwrap()))
}

fn encode_path(path: &str) -> String {
    let mut url = String::new();
    for byte in path.bytes() {
        match byte {
            b'\\' if cfg!(windows) => url.push('/'),
            b if b.is_ascii_alphanumeric() || b"/-._~:".contains(&b) => url.push(char::from(b)),
            b => {
                use std::fmt::Write as _;
                write!(url, "%{b:02X}").unwrap();
            }
        }
    }
    url
}

fn local_name(unicode: &'static str, latin: &'static str, ascii: &'static str) -> &'static str {
    #[cfg(windows)]
    match unsafe { windows_sys::Win32::Globalization::GetACP() } {
        936 | 54936 | 65001 => unicode,
        1252 => latin,
        _ => ascii,
    }
    #[cfg(not(windows))]
    {
        let _ = (latin, ascii);
        unicode
    }
}

fn svn(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("svn")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("SVN 1.14");
    assert!(
        output.status.success(),
        "svn {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn request(method: &str, payload: Value) -> Value {
    let operation = payload["operation"].as_str().unwrap_or(method).to_owned();
    handle(method, payload, &Cancellation::default())
        .unwrap_or_else(|error| panic!("{method}/{operation}: {} ({})", error.message, error.kind))
}

fn root_request(method: &str, root: &Path, mut payload: Value) -> Value {
    payload["root"] = json!(root);
    request(method, payload)
}

fn entries(root: &Path) -> Vec<Value> {
    root_request("status", root, json!({}))["entries"]
        .as_array()
        .unwrap()
        .clone()
}

#[test]
fn write_metadata_rejects_oversized_values_and_control_characters() {
    let fixture = Repos::new();
    for params in [
        json!({"operation":"set_property","path":"text.txt","name":"qa\u{1b}","value":"valid"}),
        json!({"operation":"set_property","path":"text.txt","name":"qa","value":"invalid\0value"}),
        json!({"operation":"set_property","path":"text.txt","name":"qa","value":"x".repeat(4 * 1024 * 1024 + 1)}),
        json!({"operation":"lock","paths":["text.txt"],"message":"bad\u{1b}comment"}),
        json!({"operation":"lock","paths":["text.txt"],"message":"x".repeat(32 * 1024 + 1)}),
        json!({"operation":"changelist","paths":["text.txt"],"name":"name\n"}),
        json!({"operation":"changelist","paths":["text.txt"],"name":"x".repeat(1025)}),
    ] {
        let mut params = params;
        params["root"] = json!(&fixture.a);
        let error = handle("write", params, &Cancellation::default()).unwrap_err();
        assert_eq!(error.kind, "invalid_params", "{}", error.message);
    }
    assert!(entries(&fixture.a).is_empty());
}

struct Repos {
    tmp: TempDir,
    a: PathBuf,
    b: PathBuf,
    url: String,
}

impl Repos {
    fn new() -> Self {
        let tmp = TempDir::new().unwrap();
        let server = tmp.path().join("repository");
        assert!(
            Command::new("svnadmin")
                .arg("create")
                .arg(&server)
                .status()
                .unwrap()
                .success()
        );
        let url = file_url(&server);
        svn(
            tmp.path(),
            &[
                "mkdir",
                &format!("{url}/trunk"),
                &format!("{url}/branches"),
                &format!("{url}/tags"),
                "-m",
                "layout",
            ],
        );
        let a = tmp.path().join("first");
        let b = tmp.path().join("second");
        request(
            "write",
            json!({"operation":"checkout","url":format!("{url}/trunk"),"destination":a}),
        );
        fs::write(a.join("text.txt"), "original\nline two\n").unwrap();
        fs::write(a.join("unchanged.txt"), "leave this file alone\n").unwrap();
        svn(&a, &["add", "text.txt", "unchanged.txt"]);
        svn(&a, &["commit", "-m", "seed"]);
        request(
            "write",
            json!({"operation":"checkout","url":format!("{url}/trunk"),"destination":b}),
        );
        Self { tmp, a, b, url }
    }
}

#[test]
fn history_is_empty_at_revision_zero() {
    let tmp = TempDir::new().unwrap();
    let repository = tmp.path().join("empty-repository");
    assert!(
        Command::new("svnadmin")
            .arg("create")
            .arg(&repository)
            .status()
            .unwrap()
            .success()
    );
    let root = tmp.path().join("empty-working-copy");
    request(
        "write",
        json!({"operation":"checkout","url":file_url(&repository),"destination":root}),
    );
    let history = root_request("read", &root, json!({"operation":"history","path":"."}));
    assert_eq!(history["revisions"], json!([]));
    assert!(history["next_before"].is_null());
}

#[test]
fn commit_diff_includes_deleted_files_when_repository_is_unavailable() {
    let fixture = Repos::new();
    let root = &fixture.a;
    svn(root, &["delete", "text.txt"]);
    fs::write(root.join("unchanged.txt"), "unrelated local edit\n").unwrap();
    fs::rename(
        fixture.tmp.path().join("repository"),
        fixture.tmp.path().join("offline-repository"),
    )
    .unwrap();

    let diff = root_request(
        "read",
        root,
        json!({"operation":"commit_diff","paths":["text.txt"]}),
    );
    let text = diff["text"].as_str().unwrap();
    assert!(text.contains("deleted path text.txt"), "{text}");
    assert!(text.contains("-original\n-line two\n"), "{text}");
    assert!(!text.contains("unchanged.txt"), "{text}");
}

#[test]
fn revision_file_bytes_reads_the_peg_revision_and_preserves_binary_data() {
    use base64::Engine as _;
    let fixture = Repos::new();
    let root = &fixture.a;
    let old = [0, 0xff, b'\r', b'\n', 0x80];
    let new = [1, 0xfe, 0, b'\n'];
    let path = "assets/test @.bin";
    fs::create_dir(root.join("assets")).unwrap();
    fs::write(root.join(path), old).unwrap();
    svn(root, &["add", "assets"]);
    svn(root, &["commit", "-m", "binary file"]);
    fs::write(root.join(path), new).unwrap();
    svn(root, &["commit", "-m", "update binary file"]);
    svn(root, &["delete", "assets/test @.bin@"]);
    svn(root, &["commit", "-m", "delete binary file"]);
    for (revision, expected) in [(3, old.as_slice()), (4, new.as_slice())] {
        let result = root_request(
            "read",
            root,
            json!({"operation":"revision_file_bytes", "path":format!("/trunk/{path}"), "revision":revision}),
        );
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(result["content"].as_str().unwrap())
                .unwrap(),
            expected
        );
    }
    let error = handle("read", json!({"root":root, "operation":"revision_file_bytes", "path":"/trunk/../assets/test.bin", "revision":3}), &Cancellation::default()).unwrap_err();
    assert_eq!(error.kind, "invalid_params");
}

#[test]
fn revision_review_focus_uses_repository_paths_even_for_sibling_changes() {
    let fixture = Repos::new();
    let full = fixture.tmp.path().join("full-repository");
    request(
        "write",
        json!({"operation":"checkout","url":fixture.url,"destination":full}),
    );
    fs::write(full.join("trunk/text.txt"), "changed in the checkout\n").unwrap();
    fs::write(
        full.join("branches/text.txt"),
        "changed outside the checkout\n",
    )
    .unwrap();
    svn(&full, &["add", "branches/text.txt"]);
    svn(&full, &["propset", "example", "root", "."]);
    svn(&full, &["propset", "example", "trunk", "trunk"]);
    svn(&full, &["commit", "-m", "Change checkout and sibling"]);

    for (target, key) in [
        ("/trunk/text.txt", "trunk/text.txt"),
        ("/branches/text.txt", "branches/text.txt"),
        ("/trunk", "trunk"),
        ("/", "."),
    ] {
        let focused = root_request(
            "read",
            &fixture.a,
            json!({"operation":"revision_review", "revision":3, "include_files":true, "focus_path":target}),
        );
        let files = focused["files"].as_array().unwrap();
        assert!(!files.is_empty(), "{target}: {focused}");
        assert!(files.iter().all(|file| file["path"] == key), "{focused}");
    }
    let range = root_request(
        "read",
        &fixture.a,
        json!({"operation":"revision_file_range","path":"/trunk/text.txt","from":2,"to":3,"added":false,"deleted":false}),
    );
    assert_eq!(range["file"]["path"], "trunk/text.txt");
}

#[test]
fn commit_registers_only_selected_new_and_missing_files() {
    let fixture = Repos::new();
    let root = &fixture.a;
    let new_file = "selected @.txt";
    fs::write(root.join("other-deletion.txt"), "keep in repository\n").unwrap();
    svn(root, &["add", "other-deletion.txt"]);
    svn(root, &["commit", "-m", "seed another tracked file"]);
    fs::remove_file(root.join("other-deletion.txt")).unwrap();
    fs::remove_file(root.join("text.txt")).unwrap();
    fs::write(root.join(new_file), "new selected content\n").unwrap();
    fs::write(root.join("unselected.txt"), "unselected new content\n").unwrap();
    fs::write(root.join("unchanged.txt"), "unselected edit\n").unwrap();
    fs::create_dir(root.join("unversioned-directory")).unwrap();
    fs::write(
        root.join("unversioned-directory/child.txt"),
        "unselected child\n",
    )
    .unwrap();

    let before = entries(root);
    let diff = root_request(
        "read",
        root,
        json!({"operation":"commit_diff","paths":[new_file,"text.txt"]}),
    );
    let diff = diff["text"].as_str().unwrap();
    assert!(diff.contains("+new selected content\n"), "{diff}");
    assert!(diff.contains("-original\n"), "{diff}");
    assert!(!diff.contains("unselected"), "{diff}");
    assert_eq!(entries(root), before);

    let error = handle(
        "write",
        json!({"root":root,"operation":"commit","paths":[new_file,"unversioned-directory"],"message":"reject directory"}),
        &Cancellation::default(),
    )
    .unwrap_err();
    assert_eq!(error.kind, "invalid_params");
    assert_eq!(entries(root), before);

    root_request(
        "write",
        root,
        json!({"operation":"commit","paths":[new_file,"text.txt"],"message":"commit selected additions and deletions"}),
    );
    svn(&fixture.b, &["update"]);
    assert_eq!(
        fs::read_to_string(fixture.b.join(new_file)).unwrap(),
        "new selected content\n"
    );
    assert!(!fixture.b.join("text.txt").exists());
    assert!(!fixture.b.join("unselected.txt").exists());
    assert!(!fixture.b.join("unversioned-directory").exists());
    assert_eq!(
        fs::read_to_string(fixture.b.join("unchanged.txt")).unwrap(),
        "leave this file alone\n"
    );
    assert!(fixture.b.join("other-deletion.txt").is_file());
    let mut remaining = before;
    remaining.retain(|entry| entry["path"] != new_file && entry["path"] != "text.txt");
    assert_eq!(entries(root), remaining);
}

#[test]
fn failed_commit_keeps_prepared_files_available_for_retry() {
    let fixture = Repos::new();
    let root = &fixture.a;
    fs::write(fixture.b.join("text.txt"), "newer repository content\n").unwrap();
    svn(&fixture.b, &["commit", "-m", "outdate the selected edit"]);
    fs::write(root.join("text.txt"), "local conflicting edit\n").unwrap();
    fs::write(root.join("new.txt"), "new file\n").unwrap();
    fs::remove_file(root.join("unchanged.txt")).unwrap();

    let error = handle(
        "write",
        json!({"root":root,"operation":"commit","paths":["new.txt","text.txt","unchanged.txt"],"message":"try stale selection"}),
        &Cancellation::default(),
    )
    .unwrap_err();
    assert!(
        error.message.contains("kept in the working copy"),
        "{error:?}"
    );
    let status = entries(root);
    assert!(
        status
            .iter()
            .any(|entry| entry["path"] == "new.txt" && entry["item"] == "added")
    );
    assert!(
        status
            .iter()
            .any(|entry| entry["path"] == "unchanged.txt" && entry["item"] == "deleted")
    );

    root_request(
        "write",
        root,
        json!({"operation":"commit","paths":["new.txt","unchanged.txt"],"message":"retry without the stale edit"}),
    );
    svn(&fixture.b, &["update"]);
    assert!(fixture.b.join("new.txt").is_file());
    assert!(!fixture.b.join("unchanged.txt").exists());
    assert_eq!(
        fs::read_to_string(root.join("text.txt")).unwrap(),
        "local conflicting edit\n"
    );
}

#[test]
fn discovery_and_precise_commits_cover_nested_copies_and_special_names() {
    let fixture = Repos::new();
    let root = &fixture.a;
    let directory = local_name("新目录", "café folder", "new folder");
    let selected = format!(
        "{directory}/{}",
        local_name("选中 @.txt", "café @.txt", "selected @.txt")
    );
    let unselected = format!(
        "{directory}/{}",
        local_name("留在本地.txt", "café local.txt", "unselected.txt")
    );
    let renamed = format!(
        "{directory}/{}",
        local_name("改名 @.txt", "renommé @.txt", "renamed @.txt")
    );
    let nested = root.join("embedded @copy");
    request(
        "write",
        json!({"operation":"checkout","url":format!("{}/trunk",fixture.url),"destination":nested}),
    );
    fs::create_dir(root.join(directory)).unwrap();
    fs::write(root.join(&selected), "one\n").unwrap();
    fs::write(root.join(&unselected), "two\n").unwrap();
    fs::write(root.join("unchanged.txt"), "locally edited\n").unwrap();

    let copies = request(
        "discover",
        json!({"roots":[fixture.tmp.path(), root.join(directory), &fixture.b]}),
    );
    let roots = copies["copies"].as_array().unwrap();
    assert_eq!(roots.len(), 3, "{copies}");
    for copy in roots {
        assert_eq!(copy["repository_url"], fixture.url);
    }
    root_request(
        "write",
        root,
        json!({"operation":"add","paths":[directory]}),
    );
    let context = root_request(
        "read",
        root,
        json!({"operation":"commit_diff","paths":[selected]}),
    );
    let context = context["text"].as_str().unwrap();
    assert!(context.contains(&format!("added directory {directory}")));
    assert!(context.contains(&selected));
    assert!(context.lines().any(|line| line == "+one"), "{context}");
    assert!(!context.contains(&unselected));
    assert!(!context.contains("locally edited"));
    assert!(!context.contains(root.to_str().unwrap()));

    root_request(
        "write",
        root,
        json!({"operation":"commit","paths":[selected],"message":"只提交选中的文件"}),
    );
    let history = root_request("read", root, json!({"operation":"history","path":"."}));
    assert_eq!(history["revisions"][0]["message"], "只提交选中的文件");
    assert_eq!(
        svn(
            root,
            &[
                "cat",
                &format!("{}/trunk/{}@", fixture.url, encode_path(&selected))
            ]
        ),
        "one\n"
    );
    assert!(
        entries(root)
            .iter()
            .any(|entry| entry["path"] == unselected && entry["item"] == "added")
    );
    assert!(
        entries(root)
            .iter()
            .any(|entry| entry["path"] == "unchanged.txt" && entry["item"] == "modified")
    );
    assert_eq!(
        svn(
            root,
            &["cat", &format!("{}/trunk/unchanged.txt", fixture.url)]
        ),
        "leave this file alone\n"
    );
    let outside = handle(
        "write",
        json!({"operation":"delete","root":root,"paths":["embedded @copy/text.txt"]}),
        &Cancellation::default(),
    )
    .unwrap_err();
    assert_eq!(outside.kind, "invalid_params");

    #[cfg(windows)]
    for path in [".SVN/wc.db", "unchanged.txt:stream"] {
        let rejected = handle(
            "read",
            json!({"operation":"editor_base","root":root,"path":path}),
            &Cancellation::default(),
        )
        .unwrap_err();
        assert_eq!(rejected.kind, "invalid_params", "{path}");
    }

    #[cfg(windows)]
    if unsafe { windows_sys::Win32::Globalization::GetACP() } == 1252 {
        let path = "中文路径.txt";
        fs::write(root.join(path), "unversioned\n").unwrap();
        let rejected = handle(
            "write",
            json!({"operation":"add","root":root,"paths":[path]}),
            &Cancellation::default(),
        )
        .unwrap_err();
        assert_eq!(rejected.kind, "svn_encoding");
    }

    root_request(
        "write",
        root,
        json!({"operation":"move","path":selected,"destination":renamed}),
    );
    let move_entries = entries(root);
    assert!(
        move_entries
            .iter()
            .any(|entry| entry["path"] == renamed && entry["item"] == "added"),
        "{move_entries:?}"
    );
    let partial_move = handle(
        "read",
        json!({"root":root,"operation":"commit_diff","paths":[renamed]}),
        &Cancellation::default(),
    )
    .unwrap_err();
    assert_eq!(partial_move.kind, "invalid_params");
    let context = root_request(
        "read",
        root,
        json!({"operation":"commit_diff","paths":[selected,renamed]}),
    );
    assert!(
        context["text"]
            .as_str()
            .unwrap()
            .contains(&format!("moved {selected} -> {renamed}"))
    );
    root_request(
        "write",
        root,
        json!({"operation":"commit","paths":[selected,renamed],"message":"move selected file"}),
    );
    assert!(root.join(renamed).is_file());
}

#[test]
fn reads_and_repository_operations_are_real() {
    let fixture = Repos::new();
    let working_copy = fixture.tmp.path().join("first@working-copy");
    fs::rename(&fixture.a, &working_copy).unwrap();
    let root = &working_copy;
    let log = root_request(
        "read",
        root,
        json!({"operation":"history","path":"text.txt"}),
    );
    assert_eq!(log["revisions"][0]["message"], "seed");
    let blame = root_request("read", root, json!({"operation":"blame","path":"text.txt"}));
    assert_eq!(blame["text"], "");
    assert_eq!(blame["blame"]["content"], "original\nline two\n");
    assert_eq!(blame["blame"]["lines"][0]["line"], 1);
    assert_eq!(blame["blame"]["lines"][0]["revision"], "2");
    let working_file = root.join("text.txt");
    fs::write(&working_file, b"fallback\0\n").unwrap();
    let fallback = root_request("read", root, json!({"operation":"blame","path":"text.txt"}));
    assert!(fallback["blame"].is_null());
    assert!(fallback["text"].as_str().unwrap().contains("fallback"));
    fs::write(&working_file, "original\nline two\n").unwrap();
    let history = root_request(
        "read",
        root,
        json!({"operation":"history","path":".","before":"1"}),
    );
    let revisions = history["revisions"].as_array().unwrap();
    assert_eq!(revisions.len(), 1);
    assert_eq!(revisions[0]["revision"], 1);
    root_request(
        "write",
        root,
        json!({"operation":"set_property","path":"text.txt","name":"qa","value":"行 1\n行 2"}),
    );
    let properties = root_request(
        "read",
        root,
        json!({"operation":"properties","path":"text.txt"}),
    );
    assert!(properties["text"].as_str().unwrap().contains("行 2"));
    root_request(
        "write",
        root,
        json!({"operation":"changelist","paths":["text.txt"],"name":"review"}),
    );
    assert!(
        entries(root)
            .iter()
            .any(|entry| entry["changelist"] == "review")
    );
    root_request(
        "write",
        root,
        json!({"operation":"changelist","paths":["text.txt"],"name":null}),
    );
    root_request(
        "write",
        root,
        json!({"operation":"set_property","path":"text.txt","name":"qa","value":null}),
    );
    assert!(!svn(root, &["proplist", "text.txt"]).contains("qa"));
    root_request("write", root, json!({"operation":"cleanup"}));
    root_request(
        "write",
        root,
        json!({"operation":"revert","paths":["text.txt"]}),
    );
    root_request(
        "write",
        root,
        json!({"operation":"lock","paths":["text.txt"],"message":"qa lock"}),
    );
    assert!(svn(root, &["info", "text.txt"]).contains("Lock Token"));
    let lock_status = |copy: &Path, remote| {
        let status = root_request("status", copy, json!({"remote":remote}));
        status["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["path"] == "text.txt")
            .expect("locked file in status")
            .clone()
    };
    let local = lock_status(root, false);
    assert_eq!(local["locked"], true);
    assert_eq!(local["lock"]["comment"], "qa lock");
    assert_eq!(local["lock"]["held_here"], true);
    assert!(
        local["lock"]["owner"]
            .as_str()
            .is_some_and(|owner| !owner.is_empty())
    );
    assert!(local["lock"]["token"].is_null());
    assert_eq!(lock_status(root, true)["lock"], local["lock"]);
    let other = lock_status(&fixture.b, true);
    assert_eq!(other["locked"], true);
    assert_eq!(other["lock"]["owner"], local["lock"]["owner"]);
    assert_eq!(other["lock"]["comment"], "qa lock");
    assert_eq!(other["lock"]["held_here"], false);
    root_request(
        "write",
        root,
        json!({"operation":"unlock","paths":["text.txt"]}),
    );
    assert!(!svn(root, &["info", "text.txt"]).contains("Lock Token"));

    let trunk = format!("{}/trunk", fixture.url);
    let branch = format!("{}/branches/feature@work", fixture.url);
    root_request(
        "write",
        root,
        json!({"operation":"copy_branch","source":trunk,"destination":branch,"message":"create branch"}),
    );
    let branches = root_request(
        "read",
        root,
        json!({"operation":"branches","url":format!("{}/branches",fixture.url)}),
    );
    assert!(branches["text"].as_str().unwrap().contains("feature@work/"));
    let tag = format!("{}/tags/v1%20release", fixture.url);
    root_request(
        "write",
        root,
        json!({"operation":"copy_branch","source":trunk,"destination":tag,"message":"create tag"}),
    );
    let targets = root_request("read", root, json!({"operation":"switch_targets"}));
    assert_eq!(
        targets["targets"],
        json!([
            {"path":"trunk","url":trunk},
            {"path":"branches/feature@work","url":format!("{}/branches/feature%40work", fixture.url)},
            {"path":"tags/v1 release","url":tag}
        ])
    );
    let switched = root_request(
        "write",
        root,
        json!({"operation":"switch","url":targets["targets"][1]["url"]}),
    );
    assert_eq!(
        switched["working_copy_url"],
        svn(root, &["info", "--show-item", "url"]).trim()
    );
    assert_eq!(
        svn(&fixture.b, &["info", "--show-item", "url"]).trim(),
        trunk
    );
    fs::write(root.join("text.txt"), "branch edit\nline two\n").unwrap();
    root_request(
        "write",
        root,
        json!({"operation":"commit","paths":["text.txt"],"message":"branch edit"}),
    );
    root_request("write", root, json!({"operation":"switch","url":trunk}));
    let dry = root_request(
        "write",
        root,
        json!({"operation":"merge","source":branch,"dry_run":true}),
    );
    assert!(dry["text"].as_str().unwrap().contains("text.txt"));
    assert_eq!(
        fs::read_to_string(root.join("text.txt")).unwrap(),
        "original\nline two\n"
    );
    root_request("write", root, json!({"operation":"merge","source":branch}));
    assert_eq!(
        fs::read_to_string(root.join("text.txt")).unwrap(),
        "branch edit\nline two\n"
    );
    let diff = root_request("read", root, json!({"operation":"diff","path":"text.txt"}));
    assert!(diff["text"].as_str().unwrap().contains("+branch edit"));
}

#[test]
fn directory_moves_copies_and_deletions_commit_without_unselected_edits() {
    let fixture = Repos::new();
    let root = &fixture.a;
    fs::create_dir_all(root.join("directory/nested")).unwrap();
    fs::write(root.join("directory/nested/text.txt"), "original\n").unwrap();
    svn(root, &["add", "directory"]);
    svn(root, &["commit", "-m", "directory seed"]);
    svn(root, &["copy", "directory", "copied"]);
    fs::write(root.join("copied/nested/text.txt"), "not selected\n").unwrap();
    root_request(
        "write",
        root,
        json!({"operation":"commit","paths":["copied"],"message":"copy directory"}),
    );
    assert_eq!(
        svn(root, &["cat", "-r", "BASE", "copied/nested/text.txt"]),
        "original\n"
    );

    root_request(
        "write",
        root,
        json!({"operation":"move","path":"directory","destination":"renamed"}),
    );
    assert!(entries(root).iter().any(|entry| {
        entry["path"] == "directory" && entry["item"] == "deleted" && entry["is_dir"] == true
    }));
    root_request(
        "write",
        root,
        json!({"operation":"commit","paths":["directory","renamed"],"message":"move directory"}),
    );
    root_request(
        "write",
        root,
        json!({"operation":"delete","paths":["renamed"]}),
    );
    let deleted = root_request("read", root, json!({"operation":"diff","path":"renamed"}));
    assert_eq!(deleted["reason"], "directory");
    root_request(
        "write",
        root,
        json!({"operation":"commit","paths":["renamed"],"message":"remove directory"}),
    );
    let changes = entries(root);
    assert_eq!(changes.len(), 1, "{changes:?}");
    assert_eq!(changes[0]["path"], "copied/nested/text.txt");
}

#[cfg(unix)]
#[test]
fn case_only_move_preserves_svn_history() {
    let fixture = Repos::new();
    let root = &fixture.a;
    root_request(
        "write",
        root,
        json!({"operation":"move","path":"text.txt","destination":"Text.TXT"}),
    );
    assert!(
        entries(root)
            .iter()
            .any(|entry| { entry["path"] == "Text.TXT" && entry["moved_from"] == "text.txt" })
    );
    root_request(
        "write",
        root,
        json!({"operation":"commit","paths":["text.txt","Text.TXT"],"message":"change file name case"}),
    );
    let log = svn(
        root,
        &["log", "-v", "-r", "3", &format!("{}/trunk", fixture.url)],
    );
    assert!(
        log.contains("A /trunk/Text.TXT (from /trunk/text.txt:2)"),
        "{log}"
    );
    assert!(log.contains("D /trunk/text.txt"), "{log}");
}

#[test]
fn update_and_resolve_text_property_and_tree_conflicts() {
    let fixture = Repos::new();
    let (a, b) = (&fixture.a, &fixture.b);
    svn(a, &["propset", "qa-delete", "base", "unchanged.txt"]);
    svn(
        a,
        &[
            "propset",
            "qa-separator",
            "base\n=======\nbase tail\n",
            "unchanged.txt",
        ],
    );
    svn(a, &["commit", "-m", "seed properties"]);
    svn(b, &["update"]);
    fs::write(a.join("text.txt"), "theirs\nline two\n").unwrap();
    fs::write(b.join("text.txt"), "mine\nline two\n").unwrap();
    svn(a, &["propset", "qa", "theirs", "unchanged.txt"]);
    svn(b, &["propset", "qa", "mine", "unchanged.txt"]);
    svn(a, &["propdel", "qa-delete", "unchanged.txt"]);
    svn(b, &["propset", "qa-delete", "mine", "unchanged.txt"]);
    svn(
        a,
        &[
            "propset",
            "qa-separator",
            "theirs\n=======\ntheirs tail\n",
            "unchanged.txt",
        ],
    );
    svn(
        b,
        &[
            "propset",
            "qa-separator",
            "mine\n=======\nmine tail\n",
            "unchanged.txt",
        ],
    );
    fs::write(a.join("new.txt"), "theirs addition").unwrap();
    fs::write(b.join("new.txt"), "mine addition").unwrap();
    svn(a, &["add", "new.txt"]);
    svn(b, &["add", "new.txt"]);
    svn(a, &["commit", "-m", "incoming"]);
    root_request("write", b, json!({"operation":"update"}));
    fs::write(b.join("legitimate.mine"), "keep this untracked file").unwrap();
    let before = entries(b);
    let untracked = before
        .iter()
        .filter(|entry| entry["item"] == "unversioned")
        .filter_map(|entry| entry["path"].as_str())
        .collect::<Vec<_>>();
    assert_eq!(untracked, ["legitimate.mine"]);
    assert!(
        before
            .iter()
            .any(|e| e["path"] == "text.txt" && e["item"] == "conflicted"),
        "{before:?}"
    );
    assert!(
        before
            .iter()
            .any(|e| e["path"] == "unchanged.txt" && e["props"] == "conflicted"),
        "{before:?}"
    );
    assert!(
        before
            .iter()
            .any(|e| e["path"] == "new.txt" && e["tree_conflicted"] == true),
        "{before:?}"
    );

    let comparison = root_request("read", b, json!({"operation":"conflict","path":"text.txt"}));
    assert!(
        comparison["views"]["base"]
            .as_str()
            .unwrap_or_default()
            .contains("original"),
        "{comparison}"
    );
    assert!(
        comparison["views"]["mine"]
            .as_str()
            .unwrap_or_default()
            .contains("mine"),
        "{comparison}"
    );
    assert!(
        comparison["views"]["incoming"]
            .as_str()
            .unwrap_or_default()
            .contains("theirs"),
        "{comparison}"
    );
    let properties = root_request(
        "read",
        b,
        json!({"operation":"conflict","path":"unchanged.txt"}),
    );
    for (view, expected) in [
        (
            "property_base",
            [
                "qa = \n",
                "qa-delete = base\n",
                "base\n=======\nbase tail\n",
            ],
        ),
        (
            "property_mine",
            [
                "qa = mine\n",
                "qa-delete = mine\n",
                "mine\n=======\nmine tail\n",
            ],
        ),
        (
            "property_incoming",
            [
                "qa = theirs\n",
                "qa-delete = \n",
                "theirs\n=======\ntheirs tail\n",
            ],
        ),
    ] {
        let value = properties["views"][view].as_str().unwrap();
        assert!(
            expected.iter().all(|expected| value.contains(expected)),
            "{view}: {value}"
        );
    }
    let tree = root_request("read", b, json!({"operation":"conflict","path":"new.txt"}));
    assert_eq!(tree["tree"]["action"], "add");
    assert_eq!(tree["tree"]["reason"], "add");
    assert_eq!(tree["tree"]["operation"], "update");
    assert_eq!(tree["tree"]["incoming"]["path"], "trunk/new.txt");
    assert_eq!(tree["views"]["working"], "mine addition");
    assert_eq!(tree["views"]["tree_incoming"], "theirs addition");
    let incoming_revision = tree["tree_incoming_revision"].as_u64().unwrap();

    let unresolved = handle(
        "write",
        json!({
            "root":b,"operation":"resolve","path":"text.txt","accept":"working","kind":"text",
        }),
        &Cancellation::default(),
    )
    .unwrap_err();
    assert!(unresolved.message.contains("conflict markers"));
    let mut large_conflict = "line that is not a conflict marker\n".repeat(150_000);
    large_conflict.push_str("<<<<<<< .mine\n");
    fs::write(b.join("text.txt"), large_conflict).unwrap();
    let unresolved_large = handle(
        "write",
        json!({"root":b,"operation":"resolve","path":"text.txt","accept":"working"}),
        &Cancellation::default(),
    )
    .unwrap_err();
    assert!(unresolved_large.message.contains("conflict markers"));

    let missing_kind = handle(
        "write",
        json!({"root":b,"operation":"resolve","path":"new.txt","accept":"theirs-full"}),
        &Cancellation::default(),
    )
    .unwrap_err();
    assert!(missing_kind.message.contains("Review all changes"));
    let stale = handle(
        "write",
        json!({
            "root":b,"operation":"resolve","path":"new.txt","accept":"theirs-full",
            "kind":"tree","incoming_revision":incoming_revision + 1,"expected_working":"mine addition",
        }),
        &Cancellation::default(),
    )
    .unwrap_err();
    assert!(stale.message.contains("changed"));
    assert_eq!(
        fs::read_to_string(b.join("new.txt")).unwrap(),
        "mine addition"
    );
    fs::write(b.join("text.txt"), "merged by user\n").unwrap();
    for (path, accept, kind) in [
        ("text.txt", "working", "text"),
        ("unchanged.txt", "theirs-full", "property"),
        ("new.txt", "theirs-full", "tree"),
    ] {
        root_request(
            "write",
            b,
            json!({
                "operation":"resolve","path":path,"accept":accept,"kind":kind,
                "incoming_revision":incoming_revision,"expected_working":"mine addition",
            }),
        );
    }
    assert!(entries(b).iter().all(|entry| entry["item"] != "conflicted"
        && entry["props"] != "conflicted"
        && entry["tree_conflicted"] == false));
    assert_eq!(
        fs::read_to_string(b.join("text.txt")).unwrap(),
        "merged by user\n"
    );
    assert_eq!(
        svn(b, &["propget", "--strict", "qa", "unchanged.txt"]),
        "theirs"
    );
    assert_eq!(
        fs::read_to_string(b.join("new.txt")).unwrap(),
        "theirs addition"
    );
}

#[test]
fn provider_handshake_and_cancellation_use_stdio() {
    use std::io::{BufRead, BufReader, Write};
    let executable = std::env::var_os("WU_PLUS_VERIFY_PROVIDER")
        .unwrap_or_else(|| env!("CARGO_BIN_EXE_wu-plus-subversion-provider").into());
    let mut child = Command::new(executable)
        .env("LANGUAGE", "zh_CN")
        .env("LC_ALL", "zh_CN.UTF-8")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})
    )
    .unwrap();
    let mut reply = String::new();
    output.read_line(&mut reply).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&reply).unwrap()["result"]["protocol_version"],
        wu_plus_subversion_provider::PROTOCOL_VERSION
    );
    let fixture = Repos::new();
    fs::write(fixture.a.join("text.txt"), "changed\nline two\n").unwrap();
    writeln!(
        input,
        "{}",
        json!({
            "jsonrpc":"2.0","id":3,"method":"status",
            "params":{"root":fixture.a,"diff_stats":true}
        })
    )
    .unwrap();
    reply.clear();
    output.read_line(&mut reply).unwrap();
    let status = serde_json::from_str::<Value>(&reply).unwrap();
    assert_eq!(
        status["result"]["entries"][0]["diff_stat"],
        json!({"added":1,"deleted":1})
    );

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let tmp = TempDir::new().unwrap();
    let addr = listener.local_addr().unwrap();
    writeln!(input, "{}", json!({
        "jsonrpc":"2.0","id":2,"method":"write",
        "params":{"operation":"checkout","url":format!("svn://{addr}/stall"),"destination":tmp.path().join("checkout")}
    })).unwrap();
    let start = std::time::Instant::now();
    let _stalled_connection = loop {
        match listener.accept() {
            Ok((connection, _)) => break connection,
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock
                    && start.elapsed().as_secs() < 8 =>
            {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(error) => panic!("SVN did not connect: {error}"),
        }
    };
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","method":"$/cancelRequest","params":{"id":2}})
    )
    .unwrap();
    reply.clear();
    output.read_line(&mut reply).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&reply).unwrap()["error"]["data"]["kind"],
        "cancelled",
        "{reply}"
    );
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[cfg(windows)]
#[test]
fn large_windows_commit_keeps_case_only_move_history() {
    let fixture = Repos::new();
    let root = &fixture.a;
    root_request(
        "write",
        root,
        json!({"operation":"move","path":"text.txt","destination":"Text.TXT"}),
    );
    let moved = entries(root);
    assert!(
        moved
            .iter()
            .any(|entry| { entry["path"] == "Text.TXT" && entry["moved_from"] == "text.txt" })
    );
    let mut paths = (0..380)
        .map(|index| format!("file {index:04} {} @.txt", "long ".repeat(20)))
        .collect::<Vec<_>>();
    assert!(paths.iter().map(|path| path.len()).sum::<usize>() > 32767);
    for path in &paths {
        fs::write(root.join(path), "added\n").unwrap();
    }
    root_request("write", root, json!({"operation":"add","paths":paths}));
    paths.extend(["text.txt".to_owned(), "Text.TXT".to_owned()]);
    root_request(
        "write",
        root,
        json!({"operation":"commit","paths":paths,"message":"case-only move and batch"}),
    );
    assert!(entries(root).is_empty());
    let history = root_request("read", root, json!({"operation":"history","path":"."}));
    assert_eq!(history["revisions"][0]["revision"], 3);
    let log = svn(
        root,
        &["log", "-v", "-r", "3", &format!("{}/trunk", fixture.url)],
    );
    assert!(
        log.contains("A /trunk/Text.TXT (from /trunk/text.txt:2)"),
        "{log}"
    );
    assert!(log.contains("D /trunk/text.txt"), "{log}");
}

#[cfg(windows)]
#[test]
fn installed_provider_supports_unicode_working_copy_and_temp_paths() {
    use std::io::{BufRead, BufReader, Write};

    let Some(executable) = std::env::var_os("WU_PLUS_VERIFY_PROVIDER") else {
        return;
    };
    let fixture = Repos::new();
    let root = fixture.tmp.path().join("中文工作副本 @");
    let temp = fixture.tmp.path().join("中文临时目录");
    fs::create_dir(&temp).unwrap();
    let mut provider = Command::new(executable)
        .env("TEMP", &temp)
        .env("TMP", &temp)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = provider.stdin.take().unwrap();
    let mut output = BufReader::new(provider.stdout.take().unwrap());
    let mut id = 0;
    let mut rpc = |method: &str, params: Value| {
        id += 1;
        writeln!(
            input,
            "{}",
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
        )
        .unwrap();
        let mut reply = String::new();
        output.read_line(&mut reply).unwrap();
        let response: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(response["id"], id);
        assert!(response["error"].is_null(), "{method}: {response}");
        response["result"].clone()
    };

    rpc("initialize", json!({}));
    rpc(
        "write",
        json!({"operation":"checkout","url":format!("{}/trunk",fixture.url),"destination":root}),
    );
    let path = "中文文件 @.txt";
    fs::write(root.join(path), "unicode working copy\n").unwrap();
    rpc(
        "write",
        json!({"operation":"add","root":root,"paths":[path]}),
    );
    rpc(
        "write",
        json!({"operation":"set_property","root":root,"path":path,"name":"wu:note","value":"属性内容"}),
    );
    rpc(
        "write",
        json!({"operation":"commit","root":root,"paths":[path],"message":"中文提交说明"}),
    );
    let history = rpc(
        "read",
        json!({"operation":"history","root":root,"path":path}),
    );
    assert_eq!(history["revisions"][0]["message"], "中文提交说明");
    let entry = rpc(
        "read",
        json!({"operation":"editor_base","root":root,"path":path}),
    );
    assert_eq!(entry["base"], "unicode working copy\n");
    drop(input);
    assert!(provider.wait().unwrap().success());
}

#[test]
fn svnserve_authentication_failure_and_password_stdin() {
    let fixture = Repos::new();
    let server = fixture.tmp.path().join("repository");
    fs::write(server.join("conf/svnserve.conf"), "[general]\nanon-access = none\nauth-access = write\npassword-db = passwd\nauthz-db = authz\nrealm = wu-plus-subversion-tests\n").unwrap();
    fs::write(
        server.join("conf/passwd"),
        "[users]\nfixture-user = fixture-password\n",
    )
    .unwrap();
    fs::write(
        server.join("conf/authz"),
        "[/]\n* =\n[/trunk]\nfixture-user = rw\n",
    )
    .unwrap();

    use std::net::{TcpListener, TcpStream};
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut command = Command::new("svnserve");
    command.arg("-d");
    if !cfg!(windows) {
        command.arg("--foreground");
    }
    let mut svnserve = command
        .args([
            "--listen-host",
            "127.0.0.1",
            "--listen-port",
            &port.to_string(),
            "-r",
        ])
        .arg(&server)
        .spawn()
        .unwrap();
    struct OnDrop<'a>(&'a mut std::process::Child);
    impl Drop for OnDrop<'_> {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let _server = OnDrop(&mut svnserve);
    let start = std::time::Instant::now();
    while TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(start.elapsed().as_secs() < 8, "svnserve failed to start");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let url = format!("svn://127.0.0.1:{port}/trunk");
    let destination = fixture.tmp.path().join("authenticated");
    let wrong = handle("write", json!({"operation":"checkout","url":url,"destination":destination,"auth":{"username":"fixture-user","password":"wrong-password"}}), &Cancellation::default()).unwrap_err();
    assert_eq!(
        wrong.kind, "authentication_before_write",
        "{}",
        wrong.message
    );
    assert!(!wrong.message.contains("wrong-password"));
    assert!(!destination.exists());
    request(
        "write",
        json!({"operation":"checkout","url":url,"destination":destination,"auth":{"username":"fixture-user","password":"fixture-password"}}),
    );
    assert_eq!(
        fs::read_to_string(destination.join("text.txt")).unwrap(),
        "original\nline two\n"
    );

    let revision = svn(
        fixture.tmp.path(),
        &["info", "--show-item", "revision", &fixture.url],
    );
    let read_bytes = |password| {
        handle(
            "read",
            json!({
                "operation": "revision_file_bytes", "root": destination, "expected_url": url,
                "path": "/trunk/text.txt", "revision": revision.trim().parse::<u64>().unwrap(),
                "auth": {"username": "fixture-user", "password": password},
            }),
            &Cancellation::default(),
        )
    };
    let denied = read_bytes("wrong-password").unwrap_err();
    assert_eq!(denied.kind, "authentication", "{}", denied.message);
    use base64::Engine as _;
    let result = read_bytes("fixture-password").unwrap();
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(result["content"].as_str().unwrap())
            .unwrap(),
        b"original\nline two\n"
    );
    fs::write(destination.join("text.txt"), "authenticated edit\n").unwrap();
    let commit = |password, expected_url: &str| {
        handle(
            "write",
            json!({
                "operation":"commit","root":destination,"expected_url":expected_url,
                "paths":["text.txt"],"message":"authenticated commit",
                "auth":{"username":"fixture-user","password":password},
            }),
            &Cancellation::default(),
        )
    };
    let denied = commit("wrong-password", &url).unwrap_err();
    assert_eq!(
        denied.kind, "authentication_before_write",
        "{}",
        denied.message
    );
    assert_eq!(
        svn(
            fixture.tmp.path(),
            &["info", "--show-item", "revision", &fixture.url]
        ),
        revision
    );
    let moved = commit("fixture-password", &format!("{url}/elsewhere")).unwrap_err();
    assert_eq!(moved.kind, "invalid_params", "{}", moved.message);
    assert_eq!(
        svn(
            fixture.tmp.path(),
            &["info", "--show-item", "revision", &fixture.url]
        ),
        revision
    );
    commit("fixture-password", &url).unwrap();
    assert_eq!(
        svn(
            fixture.tmp.path(),
            &["cat", &format!("{}/trunk/text.txt", fixture.url)]
        ),
        "authenticated edit\n"
    );

    let review = |revision, password, include_files, focus_path: Option<&str>| {
        handle(
            "read",
            json!({
                "root":destination,"operation":"revision_review","revision":revision,
                "include_files":include_files,"focus_path":focus_path,
                "auth":{"username":"fixture-user","password":password},
            }),
            &Cancellation::default(),
        )
    };
    let stats = review(3, "fixture-password", false, None).unwrap();
    assert_eq!(stats["stats"], json!({"added":1,"deleted":2}));
    let full = review(3, "fixture-password", true, None).unwrap();
    assert_eq!(full["stats"], stats["stats"]);
    assert_eq!(full["files"][0]["path"], "trunk/text.txt");
    assert_eq!(full["files"][0]["head"], "authenticated edit\n");
    let focused = review(3, "fixture-password", true, Some("/trunk/text.txt")).unwrap();
    assert_eq!(focused["files"], full["files"]);
    let layout = review(1, "fixture-password", true, None).unwrap();
    assert_eq!(layout["revision"], 1);
    assert_eq!(layout["message"], "");
    assert_eq!(
        review(3, "wrong-password", true, None).unwrap_err().kind,
        "authentication"
    );
}

#[cfg(unix)]
#[test]
fn cancellation_after_a_commit_started_has_an_uncertain_outcome() {
    use std::os::unix::fs::PermissionsExt as _;

    let fixture = Repos::new();
    let server = fixture.tmp.path().join("repository");
    let hook = server.join("hooks/post-commit");
    let marker = server.join("conf/commit-started");
    fs::write(
        &hook,
        "#!/bin/sh\n: > \"$1/conf/commit-started\"\nexec sleep 30\n",
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(fixture.a.join("text.txt"), "committed before disconnect\n").unwrap();

    let cancellation = Cancellation::default();
    let error = std::thread::scope(|scope| {
        let worker = scope.spawn(|| {
            handle(
                "write",
                json!({"operation":"commit","root":fixture.a,"paths":["text.txt"],"message":"cancel during hook"}),
                &cancellation,
            )
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        while !marker.exists() && !worker.is_finished() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        cancellation.cancel();
        assert!(marker.exists(), "the post-commit hook did not start");
        worker.join().unwrap().unwrap_err()
    });
    assert_eq!(error.kind, "uncertain", "{}", error.message);
    assert_eq!(
        svn(
            fixture.tmp.path(),
            &["cat", &format!("{}/trunk/text.txt", fixture.url)]
        ),
        "committed before disconnect\n"
    );
}

#[test]
fn directory_externals_are_listed_as_separate_working_copies() {
    let fixture = Repos::new();
    svn(
        &fixture.a,
        &[
            "propset",
            "svn:externals",
            "^/trunk external-copy\n^/trunk/text.txt external-file.txt",
            ".",
        ],
    );
    root_request(
        "write",
        &fixture.a,
        json!({"operation":"update","with_externals":true}),
    );
    let found = request("discover", json!({"roots":[fixture.a]}));
    assert_eq!(found["copies"].as_array().unwrap().len(), 2, "{found}");
    let external = fixture.a.join("external-copy");
    fs::write(external.join("text.txt"), "external local change\n").unwrap();
    assert!(
        entries(&external)
            .iter()
            .any(|entry| entry["path"] == "text.txt" && entry["item"] == "modified")
    );
    assert!(
        !entries(&fixture.a)
            .iter()
            .any(|entry| entry["path"] == "external-copy/text.txt")
    );
    let unchanged = handle(
        "write",
        json!({
            "root":fixture.a,"operation":"set_property","path":"external-file.txt",
            "name":"qa","value":"file external",
        }),
        &Cancellation::default(),
    )
    .unwrap_err();
    assert_eq!(unchanged.kind, "invalid_params");
    fs::write(
        fixture.a.join("external-file.txt"),
        "local file external change\n",
    )
    .unwrap();
    let parent_entries = entries(&fixture.a);
    assert!(
        parent_entries
            .iter()
            .any(|entry| entry["path"] == "external-file.txt" && entry["file_external"] == true),
        "{parent_entries:?}"
    );
    let result = handle("write", json!({
        "root":fixture.a,"operation":"commit","paths":["external-file.txt"],"message":"outside the working copy"
    }), &Cancellation::default()).unwrap_err();
    assert_eq!(result.kind, "invalid_params");
}

#[test]
fn native_diff_snapshots_and_history_file_changes() {
    let fixture = Repos::new();
    let root = &fixture.a;
    let initial = (1..=40)
        .map(|line| format!("line {line}\n"))
        .collect::<String>();
    fs::write(root.join("text.txt"), &initial).unwrap();
    let seed = root_request(
        "write",
        root,
        json!({"operation":"commit","paths":["text.txt"],"message":"Prepare distant changes"}),
    );
    assert!(seed["text"].as_str().unwrap().contains("revision 3"));
    let working = initial
        .replace(
            "line 2\n",
            "Cannot display: file marked as a binary type.\n",
        )
        .replace("line 38\n", "new second chunk\n");
    fs::write(root.join("text.txt"), &working).unwrap();
    let baseline = root_request(
        "read",
        root,
        json!({"operation":"editor_base","path":"text.txt"}),
    );
    assert_eq!(baseline["base"], initial);
    let blame = root_request(
        "read",
        root,
        json!({"operation":"blame","path":"text.txt","editor":true}),
    );
    assert_eq!(blame["text"], "");
    assert_eq!(blame["blame"]["content"], working);
    let spans = blame["blame"]["lines"].as_array().unwrap();
    assert_eq!(spans.len(), 3);
    assert_eq!(spans[0]["line"], 1);
    assert_eq!(spans[0]["end_line"], 1);
    assert_eq!(spans[1]["line"], 3);
    assert_eq!(spans[1]["end_line"], 37);
    assert_eq!(spans[2]["line"], 39);
    assert_eq!(spans[2]["end_line"], 40);
    let diff = root_request("read", root, json!({"operation":"diff","path":"text.txt"}));
    assert_eq!(diff["file"]["base"], initial);
    assert_eq!(diff["file"]["head"], working);
    assert_eq!(diff["file"]["from"], "BASE");
    assert_eq!(diff["file"]["to"], "WORKING");
    assert_eq!(
        diff["text"]
            .as_str()
            .unwrap()
            .lines()
            .filter(|line| line.starts_with("@@"))
            .count(),
        2
    );

    let name = local_name("中文 @.txt", "café @.txt", "new @.txt");
    fs::write(root.join(name), "added content\n").unwrap();
    root_request("write", root, json!({"operation":"add","paths":[name]}));
    let baseline = root_request("read", root, json!({"operation":"editor_base","path":name}));
    assert_eq!(baseline["base"], "");
    let diff = root_request("read", root, json!({"operation":"diff","path":name}));
    assert_eq!(diff["file"]["base"], "");
    assert_eq!(diff["file"]["head"], "added content\n");
    fs::write(root.join("binary.dat"), [0, 1, 2]).unwrap();
    let baseline = root_request(
        "read",
        root,
        json!({"operation":"editor_base","path":"binary.dat"}),
    );
    assert!(baseline["base"].is_null());
    let overview = root_request("read", root, json!({"operation":"worktree_diff"}));
    let focused = root_request(
        "read",
        root,
        json!({"operation":"worktree_diff","focus_path":"text.txt"}),
    );
    assert_eq!(focused["other"], json!([]));
    assert_eq!(focused["limited"], false);
    assert_eq!(
        focused["files"],
        json!([overview["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|file| file["path"] == "text.txt")
            .unwrap()])
    );
    let focused = root_request(
        "read",
        root,
        json!({"operation":"worktree_diff","focus_path":name}),
    );
    assert_eq!(focused["files"][0]["path"], name);
    assert_eq!(focused["files"][0]["base"], "");
    let files = overview["files"].as_array().unwrap();
    assert_eq!(files.len(), 2);
    assert!(
        files
            .iter()
            .any(|file| file["path"] == name && file["base"] == "")
    );
    assert!(
        files
            .iter()
            .any(|file| file["path"] == "text.txt" && file["head"] == working)
    );
    assert_eq!(overview["other"], json!(["binary.dat"]));
    assert_eq!(overview["limited"], false);
    fs::write(root.join("new notes.md"), "one\ntwo\n").unwrap();
    let status = root_request("status", root, json!({"diff_stats":true}));
    let stats = |path: &str| {
        &status["entries"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["path"] == path)
            .unwrap()["diff_stat"]
    };
    assert_eq!(*stats("text.txt"), json!({"added":2,"deleted":2}));
    assert_eq!(*stats(name), json!({"added":1,"deleted":0}));
    assert_eq!(*stats("new notes.md"), json!({"added":2,"deleted":0}));
    assert!(stats("binary.dat").is_null());
    root_request(
        "write",
        root,
        json!({"operation":"commit","paths":[name,"text.txt"],"message":"Save two chunks and a new file"}),
    );

    let history = root_request("read", root, json!({"operation":"history","path":"."}));
    let latest = &history["revisions"][0];
    assert_eq!(latest["revision"], 4);
    assert_eq!(latest["message"], "Save two chunks and a new file");
    assert!(latest["paths"].as_array().unwrap().iter().any(|entry| {
        entry["path"] == format!("/trunk/{name}")
            && entry["action"] == "A"
            && entry["kind"] == "file"
    }));
    let stats = root_request(
        "read",
        root,
        json!({"operation":"revision_review","revision":4}),
    );
    assert_eq!(stats["stats"], json!({"added":3,"deleted":2}));
    assert!(stats["files"].is_null());
    let review = root_request(
        "read",
        root,
        json!({"operation":"revision_review","revision":4,"include_files":true}),
    );
    assert_eq!(review["stats"], stats["stats"]);
    assert_eq!(review["message"], latest["message"]);
    assert_eq!(review["author"], latest["author"]);
    assert_eq!(review["date"], latest["date"]);
    assert_eq!(review["files"].as_array().unwrap().len(), 2);
    assert!(review["files"].as_array().unwrap().iter().any(|file| {
        file["path"] == "trunk/text.txt" && file["base"] == initial && file["head"] == working
    }));
    let focused_review = root_request(
        "read",
        root,
        json!({
            "operation":"revision_review","revision":4,"include_files":true,
            "focus_path":"/trunk/text.txt"
        }),
    );
    assert_eq!(
        focused_review["files"],
        json!([review["files"]
            .as_array()
            .unwrap()
            .iter()
            .find(|file| file["path"] == "trunk/text.txt")
            .unwrap()])
    );
    assert_eq!(focused_review["files"][0]["from"], "r3");
    assert_eq!(focused_review["files"][0]["to"], "r4");
    assert_eq!(focused_review["other"], json!([]));
    assert_eq!(focused_review["message"], review["message"]);
    assert_eq!(focused_review["author"], review["author"]);
    assert_eq!(focused_review["date"], review["date"]);
    assert!(focused_review["stats"].is_null());
    let layout = root_request(
        "read",
        root,
        json!({"operation":"revision_review","revision":1,"include_files":true}),
    );
    assert_eq!(layout["stats"], json!({"added":0,"deleted":0}));
    assert_eq!(layout["files"].as_array().unwrap().len(), 3);

    let added = review["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|file| file["path"] == format!("trunk/{name}"))
        .unwrap();
    assert_eq!(added["base"], "");
    assert_eq!(added["head"], "added content\n");
    root_request("write", root, json!({"operation":"delete","paths":[name]}));
    let deleted = root_request("read", root, json!({"operation":"diff","path":name}));
    assert_eq!(deleted["file"]["base"], "added content\n");
    assert_eq!(deleted["file"]["head"], "");
    root_request(
        "write",
        root,
        json!({"operation":"commit","paths":[name],"message":"Delete the special filename"}),
    );
    let deleted = root_request(
        "read",
        root,
        json!({"operation":"revision_review","revision":5,"include_files":true,"focus_path":format!("/trunk/{name}")}),
    );
    assert_eq!(deleted["files"][0]["base"], "added content\n");
    assert_eq!(deleted["files"][0]["head"], "");

    root_request(
        "write",
        root,
        json!({"operation":"set_property","path":"text.txt","name":"qa","value":"review-ok"}),
    );
    let prop_diff = root_request("read", root, json!({"operation":"diff","path":"text.txt"}));
    assert!(prop_diff["file"].is_null());
    assert_eq!(prop_diff["details"]["kind"], "properties");
    assert_eq!(prop_diff["details"]["base"], "");
    assert_eq!(prop_diff["details"]["head"], "qa = review-ok\n");
    let overview = root_request("read", root, json!({"operation":"worktree_diff"}));
    assert!(
        overview["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|file| { file["path"] == "text.txt" && file["kind"] == "properties" })
    );

    fs::write(root.join("text.txt"), "content and properties\n").unwrap();
    let combined = root_request("read", root, json!({"operation":"diff","path":"text.txt"}));
    assert_eq!(combined["file"]["head"], "content and properties\n");
    assert_eq!(combined["details"]["head"], "qa = review-ok\n");
    let summary = root_request(
        "read",
        root,
        json!({"operation":"commit_diff","paths":["text.txt"]}),
    );
    let summary = summary["text"].as_str().unwrap();
    assert!(summary.contains("+content and properties"));
    assert!(summary.contains("qa"));
    assert!(summary.contains("review-ok"));
    assert!(!summary.contains("binary.dat"));
    fs::write(
        root.join("text.txt"),
        "多行说明
"
        .repeat(5000),
    )
    .unwrap();
    let limited = root_request(
        "read",
        root,
        json!({"operation":"commit_diff","paths":["text.txt"]}),
    );
    let limited = limited["text"].as_str().unwrap();
    assert!(limited.len() <= 20_000);
    assert!(limited.ends_with("[SVN diff truncated]\n"));
    fs::write(root.join("text.txt"), "content and properties\n").unwrap();

    root_request(
        "write",
        root,
        json!({"operation":"commit","paths":["text.txt"],"message":"Save content and properties"}),
    );
    let historical = root_request(
        "read",
        root,
        json!({"operation":"revision_review","revision":6,"include_files":true,"focus_path":"/trunk/text.txt"}),
    );
    let files = historical["files"].as_array().unwrap();
    assert_eq!(files.len(), 2);
    assert_eq!(files[0]["head"], "content and properties\n");
    assert_eq!(files[1]["kind"], "properties");
    assert_eq!(files[1]["head"], "qa = review-ok\n");

    let range = root_request(
        "read",
        root,
        json!({"operation":"revision_file_range","path":"/trunk/text.txt","from":3,"to":6,"added":false,"deleted":false}),
    );
    assert_eq!(range["file"]["base"], initial);
    assert_eq!(range["file"]["head"], "content and properties\n");
    assert_eq!(range["file"]["from"], "r3");
    assert_eq!(range["file"]["to"], "r6");
    assert_eq!(range["details"]["head"], "qa = review-ok\n");
    let deleted_range = root_request(
        "read",
        root,
        json!({"operation":"revision_file_range","path":format!("/trunk/{name}"),"from":4,"to":6,"added":false,"deleted":true}),
    );
    assert_eq!(deleted_range["file"]["base"], "added content\n");
    assert_eq!(deleted_range["file"]["head"], "");

    let moved = "renamed @.txt";
    root_request(
        "write",
        root,
        json!({"operation":"move","path":"text.txt","destination":moved}),
    );
    for path in ["text.txt", moved] {
        let diff = root_request("read", root, json!({"operation":"diff","path":path}));
        assert!(diff["file"].is_null(), "{diff:?}");
        assert_eq!(diff["details"]["kind"], "path");
        assert_eq!(diff["details"]["base"], "text.txt\n");
        assert_eq!(diff["details"]["head"], format!("{moved}\n"));
    }
    fs::write(root.join(moved), "edited after move\n").unwrap();
    let changed = root_request("read", root, json!({"operation":"diff","path":"text.txt"}));
    assert_eq!(changed["file"]["path"], moved);
    assert_eq!(changed["file"]["base"], "content and properties\n");
    assert_eq!(changed["file"]["head"], "edited after move\n");

    fs::create_dir(root.join("new-folder")).unwrap();
    root_request(
        "write",
        root,
        json!({"operation":"add","paths":["new-folder"]}),
    );
    let directory = root_request(
        "read",
        root,
        json!({"operation":"diff","path":"new-folder"}),
    );
    assert_eq!(directory["details"]["head"], "new-folder\n");
    let binary = root_request(
        "read",
        root,
        json!({"operation":"diff","path":"binary.dat"}),
    );
    assert_eq!(binary["reason"], "binary");
    assert!(binary["file"].is_null());
}

#[test]
fn revision_diff_reads_content_and_properties_when_a_file_is_added() {
    let fixture = Repos::new();
    let root = &fixture.a;
    fs::write(root.join("new.txt"), "new content\n").unwrap();
    svn(root, &["add", "new.txt"]);
    svn(root, &["propset", "qa", "new value", "new.txt"]);
    svn(root, &["commit", "-m", "file with property"]);
    let revision = root_request(
        "read",
        root,
        json!({"operation":"diff","path":"new.txt","revision":"3"}),
    );
    assert_eq!(revision["file"]["base"], "");
    assert_eq!(revision["file"]["head"], "new content\n");
    assert_eq!(revision["details"]["base"], "");
    assert_eq!(revision["details"]["head"], "qa = new value\n");
}

#[test]
fn register_missing_delete_and_resolve_head_revision_diff() {
    let fixture = Repos::new();
    let root = &fixture.a;
    fs::remove_file(root.join("unchanged.txt")).unwrap();
    let missing = root_request(
        "read",
        root,
        json!({"operation":"diff","path":"unchanged.txt"}),
    );
    assert_eq!(missing["file"]["base"], "leave this file alone\n");
    assert_eq!(missing["file"]["head"], "");
    root_request(
        "write",
        root,
        json!({"operation":"delete","paths":["unchanged.txt"]}),
    );
    assert!(
        entries(root)
            .iter()
            .any(|entry| entry["path"] == "unchanged.txt" && entry["item"] == "deleted")
    );
    root_request(
        "write",
        root,
        json!({"operation":"revert","paths":["unchanged.txt"]}),
    );
    assert!(root.join("unchanged.txt").is_file());

    fs::write(root.join("text.txt"), "committed at head\n").unwrap();
    root_request(
        "write",
        root,
        json!({"operation":"commit","paths":["text.txt"],"message":"HEAD content"}),
    );
    let diff = root_request(
        "read",
        root,
        json!({"operation":"diff","path":"text.txt","revision":"HEAD"}),
    );
    assert_eq!(diff["file"]["from"], "r2");
    assert_eq!(diff["file"]["to"], "r3");
    assert_eq!(diff["file"]["head"], "committed at head\n");
}
