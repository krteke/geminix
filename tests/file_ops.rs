use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

use geminix::paths::AppPaths;
use geminix::state::WorkspaceLedger;
use geminix::tools::{AgentTools, FileOp, FileOpKind, FileOpsArgs, MAX_COPY_FILES};
use tempfile::{TempDir, tempdir};
use tokio_util::sync::CancellationToken;

struct TestWorkspace {
    _temp: TempDir,
    root: PathBuf,
    paths: AppPaths,
    tools: AgentTools,
}

impl TestWorkspace {
    fn new() -> Self {
        Self::with_allowlist(include_str!("../config.toml"))
    }

    fn with_allowlist(allowlist_toml: &str) -> Self {
        let temp = tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(&root).unwrap();
        let allowlist = temp.path().join("config.toml");
        fs::write(&allowlist, allowlist_toml).unwrap();
        let paths = AppPaths::from_base(&temp.path().join("xdg"));
        let tools = AgentTools::new_with_paths(
            &root,
            &allowlist,
            false,
            paths.protected_dirs(),
            Vec::new(),
            false,
            &paths,
        )
        .unwrap();
        Self {
            _temp: temp,
            root,
            paths,
            tools,
        }
    }

    fn path(&self) -> &Path {
        &self.root
    }

    fn load_ledger(&self) -> WorkspaceLedger {
        let canonical = fs::canonicalize(&self.root).unwrap();
        WorkspaceLedger::load_at(&self.root, self.paths.workspace_ledger_path(&canonical)).unwrap()
    }
}

fn mkdir_op(path: &str) -> FileOp {
    FileOp {
        op: FileOpKind::Mkdir,
        path: Some(path.into()),
        from: None,
        to: None,
        from_workspace: None,
        to_workspace: None,
        overwrite: false,
    }
}

fn move_op(from: &str, to: &str, overwrite: bool) -> FileOp {
    FileOp {
        op: FileOpKind::Move,
        path: None,
        from: Some(from.into()),
        to: Some(to.into()),
        from_workspace: None,
        to_workspace: None,
        overwrite,
    }
}

fn copy_op(from: &str, to: &str, overwrite: bool) -> FileOp {
    FileOp {
        op: FileOpKind::Copy,
        path: None,
        from: Some(from.into()),
        to: Some(to.into()),
        from_workspace: None,
        to_workspace: None,
        overwrite,
    }
}

#[tokio::test]
async fn file_ops_mkdir_creates_nested_directories_and_is_idempotent() {
    let ws = TestWorkspace::new();

    let first = ws
        .tools
        .file_ops(
            FileOpsArgs {
                ops: vec![mkdir_op("docs/2026/images")],
                dry_run: false,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(
        first.contains("[FILE OPS] 1 operation(s) applied"),
        "{first}"
    );
    assert!(first.contains("(create)"), "{first}");
    assert!(ws.path().join("docs/2026/images").is_dir());

    let second = ws
        .tools
        .file_ops(
            FileOpsArgs {
                ops: vec![mkdir_op("docs/2026/images")],
                dry_run: false,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(second.contains("(exists)"), "{second}");
    assert!(ws.path().join("docs/2026/images").is_dir());
}

#[tokio::test]
async fn file_ops_moves_binary_file_and_records_workspace_ledger() {
    let ws = TestWorkspace::new();
    let binary: Vec<u8> = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0xFF];
    fs::write(ws.path().join("diagram.png"), &binary).unwrap();

    let output = ws
        .tools
        .file_ops(
            FileOpsArgs {
                ops: vec![move_op("diagram.png", "assets/img/diagram.png", false)],
                dry_run: false,
            },
            CancellationToken::new(),
        )
        .await;

    assert!(
        output.contains("[FILE OPS] 1 operation(s) applied"),
        "{output}"
    );
    assert!(!ws.path().join("diagram.png").exists());
    assert_eq!(
        fs::read(ws.path().join("assets/img/diagram.png")).unwrap(),
        binary
    );
    let ledger = ws.load_ledger();
    assert_eq!(ledger.data().recent_file_ops.len(), 1);
    assert!(
        ledger.data().recent_file_ops[0]
            .summary
            .contains("move diagram.png -> assets/img/diagram.png")
    );
}

#[tokio::test]
async fn file_ops_copies_binary_file_preserving_source_and_bytes() {
    let ws = TestWorkspace::new();
    let payload: Vec<u8> = (0u8..=255).collect();
    fs::write(ws.path().join("raw.bin"), &payload).unwrap();

    let output = ws
        .tools
        .file_ops(
            FileOpsArgs {
                ops: vec![copy_op("raw.bin", "backup/raw.bin", false)],
                dry_run: false,
            },
            CancellationToken::new(),
        )
        .await;

    assert!(output.contains("copied: 1 file(s), 256 bytes"), "{output}");
    assert_eq!(fs::read(ws.path().join("raw.bin")).unwrap(), payload);
    assert_eq!(fs::read(ws.path().join("backup/raw.bin")).unwrap(), payload);
}

#[tokio::test]
async fn file_ops_chains_mkdir_move_and_copy_in_single_batch() {
    let ws = TestWorkspace::new();
    fs::write(ws.path().join("draft.md"), "# Draft\n").unwrap();
    fs::write(ws.path().join("cover.jpg"), b"\xFF\xD8\xFF\xE0jpeg").unwrap();

    let output = ws
        .tools
        .file_ops(
            FileOpsArgs {
                ops: vec![
                    mkdir_op("published/media"),
                    move_op("draft.md", "published/index.md", false),
                    move_op("cover.jpg", "published/media/cover.jpg", false),
                    copy_op("published/index.md", "archive/index.md", false),
                ],
                dry_run: false,
            },
            CancellationToken::new(),
        )
        .await;

    assert!(
        output.contains("[FILE OPS] 4 operation(s) applied"),
        "{output}"
    );
    assert!(!ws.path().join("draft.md").exists());
    assert!(!ws.path().join("cover.jpg").exists());
    assert_eq!(
        fs::read_to_string(ws.path().join("published/index.md")).unwrap(),
        "# Draft\n"
    );
    assert_eq!(
        fs::read(ws.path().join("published/media/cover.jpg")).unwrap(),
        b"\xFF\xD8\xFF\xE0jpeg"
    );
    assert_eq!(
        fs::read_to_string(ws.path().join("archive/index.md")).unwrap(),
        "# Draft\n"
    );
}

#[tokio::test]
async fn file_ops_moves_and_copies_directories_recursively() {
    let ws = TestWorkspace::new();
    fs::create_dir_all(ws.path().join("chapter1/img")).unwrap();
    fs::write(ws.path().join("chapter1/notes.md"), "notes").unwrap();
    fs::write(ws.path().join("chapter1/img/a.png"), b"\x89PNG").unwrap();

    let output = ws
        .tools
        .file_ops(
            FileOpsArgs {
                ops: vec![
                    copy_op("chapter1", "backup/chapter1", false),
                    move_op("chapter1", "book/01-intro", false),
                ],
                dry_run: false,
            },
            CancellationToken::new(),
        )
        .await;

    assert!(
        output.contains("[FILE OPS] 2 operation(s) applied"),
        "{output}"
    );
    assert!(!ws.path().join("chapter1").exists());
    assert_eq!(
        fs::read_to_string(ws.path().join("backup/chapter1/notes.md")).unwrap(),
        "notes"
    );
    assert_eq!(
        fs::read(ws.path().join("backup/chapter1/img/a.png")).unwrap(),
        b"\x89PNG"
    );
    assert_eq!(
        fs::read_to_string(ws.path().join("book/01-intro/notes.md")).unwrap(),
        "notes"
    );
    assert_eq!(
        fs::read(ws.path().join("book/01-intro/img/a.png")).unwrap(),
        b"\x89PNG"
    );
}

#[tokio::test]
async fn file_ops_dry_run_validates_plan_without_touching_disk() {
    let ws = TestWorkspace::new();
    fs::write(ws.path().join("a.txt"), "data").unwrap();

    let output = ws
        .tools
        .file_ops(
            FileOpsArgs {
                ops: vec![mkdir_op("out"), move_op("a.txt", "out/a.txt", false)],
                dry_run: true,
            },
            CancellationToken::new(),
        )
        .await;

    assert!(
        output.contains("[DRY RUN] 2 operation(s) validated"),
        "{output}"
    );
    assert!(ws.path().join("a.txt").exists());
    assert!(!ws.path().join("out").exists());
    assert!(ws.load_ledger().data().recent_file_ops.is_empty());
}

#[tokio::test]
async fn file_ops_rejects_silent_overwrite_without_applying_earlier_ops() {
    let ws = TestWorkspace::new();
    fs::write(ws.path().join("src.png"), b"new-image").unwrap();
    fs::write(ws.path().join("dst.png"), b"existing-image").unwrap();

    let output = ws
        .tools
        .file_ops(
            FileOpsArgs {
                ops: vec![
                    mkdir_op("should_not_be_created"),
                    move_op("src.png", "dst.png", false),
                ],
                dry_run: false,
            },
            CancellationToken::new(),
        )
        .await;

    assert!(output.starts_with("[ERROR]"), "{output}");
    assert!(output.contains("destination already exists"), "{output}");
    assert!(!ws.path().join("should_not_be_created").exists());
    assert_eq!(fs::read(ws.path().join("src.png")).unwrap(), b"new-image");
    assert_eq!(
        fs::read(ws.path().join("dst.png")).unwrap(),
        b"existing-image"
    );
}

#[tokio::test]
async fn file_ops_overwrite_true_replaces_existing_file_only() {
    let ws = TestWorkspace::new();
    fs::write(ws.path().join("new.bin"), b"v2").unwrap();
    fs::write(ws.path().join("target.bin"), b"v1").unwrap();

    let output = ws
        .tools
        .file_ops(
            FileOpsArgs {
                ops: vec![move_op("new.bin", "target.bin", true)],
                dry_run: false,
            },
            CancellationToken::new(),
        )
        .await;

    assert!(output.contains("[overwrite]"), "{output}");
    assert!(!ws.path().join("new.bin").exists());
    assert_eq!(fs::read(ws.path().join("target.bin")).unwrap(), b"v2");
}

#[tokio::test]
async fn file_ops_rejects_overwriting_existing_directory_even_with_overwrite_true() {
    let ws = TestWorkspace::new();
    fs::create_dir_all(ws.path().join("src_dir")).unwrap();
    fs::create_dir_all(ws.path().join("dst_dir")).unwrap();
    fs::write(ws.path().join("src_dir/a.txt"), "a").unwrap();
    fs::write(ws.path().join("dst_dir/keep.txt"), "keep").unwrap();

    let output = ws
        .tools
        .file_ops(
            FileOpsArgs {
                ops: vec![move_op("src_dir", "dst_dir", true)],
                dry_run: false,
            },
            CancellationToken::new(),
        )
        .await;

    assert!(output.starts_with("[ERROR]"), "{output}");
    assert!(
        output.contains("overwriting existing directories is not allowed"),
        "{output}"
    );
    assert!(ws.path().join("dst_dir/keep.txt").exists());
}

#[tokio::test]
async fn file_ops_rejects_moving_directory_into_itself() {
    let ws = TestWorkspace::new();
    fs::create_dir_all(ws.path().join("docs")).unwrap();

    let output = ws
        .tools
        .file_ops(
            FileOpsArgs {
                ops: vec![move_op("docs", "docs/nested", false)],
                dry_run: false,
            },
            CancellationToken::new(),
        )
        .await;

    assert!(output.starts_with("[ERROR]"), "{output}");
    assert!(
        output.contains("destination cannot be inside source"),
        "{output}"
    );
}

#[tokio::test]
async fn file_ops_rejects_moving_same_source_twice_in_one_batch() {
    let ws = TestWorkspace::new();
    fs::write(ws.path().join("a.txt"), "hello").unwrap();

    let output = ws
        .tools
        .file_ops(
            FileOpsArgs {
                ops: vec![
                    move_op("a.txt", "b.txt", false),
                    move_op("a.txt", "c.txt", false),
                ],
                dry_run: false,
            },
            CancellationToken::new(),
        )
        .await;

    assert!(output.starts_with("[ERROR]"), "{output}");
    assert!(output.contains("source does not exist"), "{output}");
    assert!(ws.path().join("a.txt").exists());
    assert!(!ws.path().join("b.txt").exists());
}

#[tokio::test]
async fn file_ops_rejects_parent_traversal_and_absolute_paths() {
    let ws = TestWorkspace::new();
    fs::write(ws.path().join("a.txt"), "hello").unwrap();

    let traversal = ws
        .tools
        .file_ops(
            FileOpsArgs {
                ops: vec![move_op("a.txt", "../escaped.txt", false)],
                dry_run: false,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(traversal.starts_with("[ERROR]"), "{traversal}");
    assert!(ws.path().join("a.txt").exists());

    let absolute = ws
        .tools
        .file_ops(
            FileOpsArgs {
                ops: vec![copy_op("/etc/hosts", "hosts.txt", false)],
                dry_run: false,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(absolute.starts_with("[ERROR]"), "{absolute}");
    assert!(!ws.path().join("hosts.txt").exists());
}

#[tokio::test]
async fn file_ops_rejects_workspace_root_as_target() {
    let ws = TestWorkspace::new();
    let output = ws
        .tools
        .file_ops(
            FileOpsArgs {
                ops: vec![mkdir_op(".")],
                dry_run: false,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(output.starts_with("[ERROR]"), "{output}");
    assert!(output.contains("workspace root"), "{output}");
}

#[tokio::test]
async fn file_ops_rejects_reserved_git_paths_including_nested_dirs() {
    let ws = TestWorkspace::new();
    fs::create_dir_all(ws.path().join("sub/.git")).unwrap();
    fs::write(ws.path().join("sub/.git/config"), "cfg").unwrap();

    let output = ws
        .tools
        .file_ops(
            FileOpsArgs {
                ops: vec![copy_op("sub", "copied_sub", false)],
                dry_run: false,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(output.starts_with("[ERROR]"), "{output}");
    assert!(!ws.path().join("copied_sub").exists());
}

#[tokio::test]
async fn file_ops_blocks_copy_and_move_of_sensitive_files() {
    let ws = TestWorkspace::new();
    fs::write(ws.path().join(".env"), "TOKEN=super-secret").unwrap();
    fs::create_dir_all(ws.path().join("bundle")).unwrap();
    fs::write(ws.path().join("bundle/.env.local"), "SECRET=1").unwrap();

    let direct = ws
        .tools
        .file_ops(
            FileOpsArgs {
                ops: vec![copy_op(".env", "notes.txt", false)],
                dry_run: false,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(direct.starts_with("[ERROR]"), "{direct}");
    assert!(direct.contains("sensitive"), "{direct}");
    assert!(!ws.path().join("notes.txt").exists());

    let nested = ws
        .tools
        .file_ops(
            FileOpsArgs {
                ops: vec![move_op("bundle", "moved_bundle", false)],
                dry_run: false,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(nested.starts_with("[ERROR]"), "{nested}");
    assert!(nested.contains("sensitive"), "{nested}");
    assert!(!ws.path().join("moved_bundle").exists());
}

#[tokio::test]
async fn file_ops_rejects_symlink_source_including_internal_alias_to_sensitive_file() {
    let ws = TestWorkspace::new();
    fs::write(ws.path().join(".env"), "SECRET=value").unwrap();
    symlink(ws.path().join(".env"), ws.path().join("harmless.txt")).unwrap();

    let output = ws
        .tools
        .file_ops(
            FileOpsArgs {
                ops: vec![copy_op("harmless.txt", "leaked.txt", false)],
                dry_run: false,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(output.starts_with("[ERROR]"), "{output}");
    assert!(output.contains("symbolic link"), "{output}");
    assert!(!ws.path().join("leaked.txt").exists());
}

#[tokio::test]
async fn file_ops_rejects_symlink_destination_even_with_overwrite_true() {
    let ws = TestWorkspace::new();
    fs::write(ws.path().join("a.txt"), "new").unwrap();
    fs::write(ws.path().join("real.txt"), "old").unwrap();
    symlink(ws.path().join("real.txt"), ws.path().join("link.txt")).unwrap();

    let output = ws
        .tools
        .file_ops(
            FileOpsArgs {
                ops: vec![copy_op("a.txt", "link.txt", true)],
                dry_run: false,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(output.starts_with("[ERROR]"), "{output}");
    assert!(output.contains("symbolic link"), "{output}");
    assert_eq!(
        fs::read_to_string(ws.path().join("real.txt")).unwrap(),
        "old"
    );
}

#[tokio::test]
async fn file_ops_enforces_write_fence_on_move_source_and_copy_destination() {
    let allowlist = include_str!("../config.toml").replace(
        "allowed_write_globs = []",
        "allowed_write_globs = [\"docs/**\"]",
    );
    let ws = TestWorkspace::with_allowlist(&allowlist);
    fs::create_dir_all(ws.path().join("src")).unwrap();
    fs::create_dir_all(ws.path().join("docs")).unwrap();
    fs::write(ws.path().join("src/readme.txt"), "hello").unwrap();

    // Copying FROM outside allowed_write_globs INTO docs/** is permitted.
    let ok = ws
        .tools
        .file_ops(
            FileOpsArgs {
                ops: vec![copy_op("src/readme.txt", "docs/readme.txt", false)],
                dry_run: false,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(ok.contains("[FILE OPS] 1 operation(s) applied"), "{ok}");
    assert!(ws.path().join("docs/readme.txt").exists());

    // Moving FROM outside allowed_write_globs mutates src/, so it must be blocked.
    let blocked_move = ws
        .tools
        .file_ops(
            FileOpsArgs {
                ops: vec![move_op("src/readme.txt", "docs/moved.txt", false)],
                dry_run: false,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(blocked_move.starts_with("[ERROR]"), "{blocked_move}");
    assert!(
        blocked_move.contains("outside the allowed write scope"),
        "{blocked_move}"
    );
    assert!(ws.path().join("src/readme.txt").exists());
}

#[tokio::test]
async fn file_ops_rejects_copy_exceeding_file_count_budget() {
    let ws = TestWorkspace::new();
    let bulk = ws.path().join("bulk");
    fs::create_dir_all(&bulk).unwrap();
    for i in 0..=MAX_COPY_FILES {
        fs::write(bulk.join(format!("f_{i:03}.txt")), "x").unwrap();
    }

    let output = ws
        .tools
        .file_ops(
            FileOpsArgs {
                ops: vec![copy_op("bulk", "copied_bulk", false)],
                dry_run: false,
            },
            CancellationToken::new(),
        )
        .await;

    assert!(output.starts_with("[ERROR]"), "{output}");
    assert!(output.contains("safety limit"), "{output}");
    assert!(!ws.path().join("copied_bulk").exists());
}

#[tokio::test]
async fn file_ops_respects_configured_max_ops_and_bytesize_copy_limit() {
    let ws = TestWorkspace::with_allowlist(
        r#"
[file_ops]
max_ops = 1
max_copy_files = 4
max_copy_size = "1 KiB"
"#,
    );
    fs::write(ws.path().join("big.bin"), vec![0xAB; 1500]).unwrap();
    fs::write(ws.path().join("small.bin"), vec![0xCD; 512]).unwrap();

    // Exceeding configured max_ops = 1 is rejected.
    let too_many = ws
        .tools
        .file_ops(
            FileOpsArgs {
                ops: vec![mkdir_op("a"), mkdir_op("b")],
                dry_run: false,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(too_many.starts_with("[ERROR]"), "{too_many}");
    assert!(too_many.contains("at most 1 operations"), "{too_many}");
    assert!(!ws.path().join("a").exists());

    // Exceeding configured max_copy_size = "1 KiB" is rejected with zero side effects.
    let too_big = ws
        .tools
        .file_ops(
            FileOpsArgs {
                ops: vec![copy_op("big.bin", "big_copy.bin", false)],
                dry_run: false,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(too_big.starts_with("[ERROR]"), "{too_big}");
    assert!(too_big.contains("safety limit"), "{too_big}");
    assert!(!ws.path().join("big_copy.bin").exists());

    // Within 1 KiB succeeds.
    let ok = ws
        .tools
        .file_ops(
            FileOpsArgs {
                ops: vec![copy_op("small.bin", "small_copy.bin", false)],
                dry_run: false,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(!ok.starts_with("[ERROR]"), "{ok}");
    assert_eq!(
        fs::read(ws.path().join("small_copy.bin")).unwrap(),
        vec![0xCD; 512]
    );
}

#[tokio::test]
async fn file_ops_respects_configured_max_copy_files_override() {
    let ws = TestWorkspace::with_allowlist(
        r#"
[file_ops]
max_copy_files = 3
"#,
    );
    let src = ws.path().join("pack");
    fs::create_dir_all(&src).unwrap();
    for i in 0..4 {
        fs::write(src.join(format!("f_{i}.txt")), "hi").unwrap();
    }

    let blocked = ws
        .tools
        .file_ops(
            FileOpsArgs {
                ops: vec![copy_op("pack", "pack_copy", false)],
                dry_run: false,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(blocked.starts_with("[ERROR]"), "{blocked}");
    assert!(blocked.contains("3 files"), "{blocked}");
    assert!(!ws.path().join("pack_copy").exists());

    fs::remove_file(src.join("f_3.txt")).unwrap();
    let allowed = ws
        .tools
        .file_ops(
            FileOpsArgs {
                ops: vec![copy_op("pack", "pack_copy", false)],
                dry_run: false,
            },
            CancellationToken::new(),
        )
        .await;
    assert!(!allowed.starts_with("[ERROR]"), "{allowed}");
    assert!(ws.path().join("pack_copy/f_2.txt").exists());
}
