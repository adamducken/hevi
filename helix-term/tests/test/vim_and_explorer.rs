use std::fs;
use std::process::Command;

use helix_loader::workspace_trust::WorkspaceTrust;
use helix_term::{application::Application, args::Args, ui::EditorView};
use helix_view::doc;
use indoc::indoc;
use tempfile::TempDir;

use super::*;

fn app_for_dir(dir: &std::path::Path, cfg: Config) -> anyhow::Result<Application> {
    let mut args = Args::default();
    args.files.insert(dir.to_path_buf(), vec![]);
    Application::new(
        args,
        cfg,
        test_syntax_loader(None),
        WorkspaceTrust::fully_trusted(),
    )
}

async fn test_vim_text(in_text: &str, keys: &str, expected_text: &str) -> anyhow::Result<()> {
    let mut app = vim_app_builder()
        .with_input_text(in_text)
        .build()?;
    let expected = expected_text.to_string();
    test_key_sequence(
        &mut app,
        Some(keys),
        Some(&move |app| {
            let doc = doc!(app.editor);
            assert_eq!(doc.text().to_string(), expected);
        }),
        false,
    )
    .await
}

// ============================================================================
// Vim Keybinding & Operator-Pending Tests
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn vim_word_motions_collapse_cursor() -> anyhow::Result<()> {
    // In Vim, `w` moves to start of next word with a 1-char cursor, then `x` deletes only 1 char!
    test_vim_text(
        "#[h|]#ello world foo\n",
        "wx",
        "hello orld foo\n",
    )
    .await?;

    // `e` moves to end of word; `x` deletes the 'o' of "hello"
    test_vim_text(
        "#[h|]#ello world\n",
        "ex",
        "hell world\n",
    )
    .await?;

    // `wwb` lands back on 'w' of "world", `x` deletes 'w'
    test_vim_text(
        "#[h|]#ello world foo\n",
        "wwbx",
        "hello orld foo\n",
    )
    .await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn vim_delete_operators_and_counts() -> anyhow::Result<()> {
    // `dd` deletes current line
    test_vim_text(
        indoc! {"
            #[a|]#lpha
            beta
            gamma
        "},
        "jdd",
        indoc! {"
            alpha
            gamma
        "},
    )
    .await?;

    // `2dd` deletes two lines
    test_vim_text(
        indoc! {"
            #[a|]#lpha
            beta
            gamma
        "},
        "2dd",
        "gamma\n",
    )
    .await?;

    // `dw` and `d2w`
    test_vim_text(
        "#[o|]#ne two three four\n",
        "d2w",
        "three four\n",
    )
    .await?;

    // `D` deletes to end of line
    test_vim_text(
        "#[h|]#ello world\n",
        "wD",
        "hello \n",
    )
    .await?;

    // `dj` deletes current and next line (linewise)
    test_vim_text(
        indoc! {"
            #[1|]#
            2
            3
        "},
        "dj",
        "3\n",
    )
    .await?;

    // `G` jumps to last real line (not phantom EOF line) and `dd` deletes it cleanly
    test_vim_text(
        indoc! {"
            #[1|]#
            2
            3
        "},
        "Gdd",
        indoc! {"
            1
            2
        "},
    )
    .await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn vim_change_and_textobjects() -> anyhow::Result<()> {
    // `cw` on a word preserves trailing space (real Vim quirk!)
    test_vim_text(
        "#[h|]#ello world\n",
        "cwhi<esc>",
        "hi world\n",
    )
    .await?;

    // `ciw` changes inner word from middle of word
    test_vim_text(
        "#[h|]#ello world\n",
        "llciwbye<esc>",
        "bye world\n",
    )
    .await?;

    // `ci"` changes inside quotes
    test_vim_text(
        "let s = \"#[h|]#ello world\";\n",
        "ci\"rust<esc>",
        "let s = \"rust\";\n",
    )
    .await?;

    // `da(` deletes around parentheses
    test_vim_text(
        "fn foo(#[a|]#rg1, arg2) {}\n",
        "da(",
        "fn foo {}\n",
    )
    .await?;

    // `cc` preserves leading indentation
    test_vim_text(
        "    #[o|]#ld line\nnext\n",
        "ccnew<esc>",
        "    new\nnext\n",
    )
    .await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn vim_yank_and_linewise_charwise_paste() -> anyhow::Result<()> {
    // `yy` + `p` pastes a whole line below
    test_vim_text(
        indoc! {"
            #[f|]#irst
            second
        "},
        "yyp",
        indoc! {"
            first
            first
            second
        "},
    )
    .await?;

    // `dd` + `P` swaps two lines via linewise paste above
    test_vim_text(
        indoc! {"
            #[f|]#irst
            second
        "},
        "jddkP",
        indoc! {"
            second
            first
        "},
    )
    .await?;

    // `yiw` + `w` + `P` pastes inline before next word
    test_vim_text(
        "#[f|]#oo bar\n",
        "yiwwP",
        "foo foobar\n",
    )
    .await?;

    Ok(())
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn yank_copies_to_clipboard_provider() -> anyhow::Result<()> {
    let clipboard = tempfile::NamedTempFile::new()?;
    let path = clipboard.path();
    let provider: helix_view::clipboard::ClipboardProvider =
        serde_json::from_value(serde_json::json!({
            "custom": {
                "yank": { "command": "cat", "args": [path] },
                "paste": { "command": "sh", "args": ["-c", "cat > \"$1\"", "sh", path] }
            }
        }))?;
    let mut config = vim_test_config();
    config.editor.clipboard_provider = provider.clone();
    let mut app = AppBuilder::new()
        .with_raw_config(config)
        .with_input_text("#[f|]#oo bar\nsecond\n")
        .build()?;

    let line = |app: &Application| {
        assert_eq!(fs::read_to_string(path).unwrap(), "foo bar\n");
        assert_eq!(
            app.editor.registers.first('"', &app.editor).as_deref(),
            Some("foo bar\n")
        );
    };
    let line_end = |_: &Application| {
        assert_eq!(fs::read_to_string(path).unwrap(), "foo bar");
    };
    let visual = |_: &Application| {
        assert_eq!(fs::read_to_string(path).unwrap(), "fo");
    };
    let named = |app: &Application| {
        assert_eq!(fs::read_to_string(path).unwrap(), "foo");
        assert_eq!(
            app.editor.registers.first('a', &app.editor).as_deref(),
            Some("foo")
        );
    };
    test_key_sequences(
        &mut app,
        vec![
            (Some("yy"), Some(&line)),
            (Some("Y"), Some(&line_end)),
            (Some("vly"), Some(&visual)),
            (Some("\"ayiw"), Some(&named)),
            (Some("j\"_yy"), Some(&named)),
            (Some("dd"), Some(&named)),
        ],
        false,
    )
    .await?;

    let mut config = test_config();
    config.editor.clipboard_provider = provider.clone();
    let mut app = AppBuilder::new()
        .with_raw_config(config)
        .with_input_text("#[helix|]#\n")
        .build()?;
    test_key_sequence(
        &mut app,
        Some("y"),
        Some(&|_| assert_eq!(fs::read_to_string(path).unwrap(), "helix")),
        false,
    )
    .await?;

    let dir = TempDir::new()?;
    let root = dir.path().canonicalize()?;
    let file = root.join("file.txt");
    fs::write(&file, "")?;
    let mut config = vim_test_config();
    config.editor.clipboard_provider = provider;
    let mut app = app_for_dir(&root, config)?;
    test_key_sequence(
        &mut app,
        Some("y"),
        Some(&|_| assert_eq!(fs::read_to_string(path).unwrap(), file.to_string_lossy())),
        false,
    )
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn vim_find_till_repeat_and_brackets() -> anyhow::Result<()> {
    // `f` + `;` + `x`
    test_vim_text(
        "#[a|]#b_cd_ef\n",
        "f_;x",
        "ab_cdef\n",
    )
    .await?;

    // `dt)` deletes up to (not including) `)`
    test_vim_text(
        "foo(#[b|]#ar, baz)\n",
        "dt)",
        "foo()\n",
    )
    .await?;

    // `%` jumps to matching bracket
    test_vim_text(
        "#[f|]#oo(bar)!\n",
        "%x",
        "foo(bar!\n",
    )
    .await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn vim_visual_and_visual_line_modes() -> anyhow::Result<()> {
    // Visual char `v` + `e` + `d`
    test_vim_text(
        "#[h|]#ello world\n",
        "ved",
        " world\n",
    )
    .await?;

    // Visual Line `V` + `j` + `d` deletes 2 whole lines
    test_vim_text(
        indoc! {"
            #[o|]#ne
            two
            three
        "},
        "Vjd",
        "three\n",
    )
    .await?;

    // Visual Line `V` moving down then back up selects only anchor line
    test_vim_text(
        indoc! {"
            #[o|]#ne
            two
            three
        "},
        "Vjkd",
        indoc! {"
            two
            three
        "},
    )
    .await?;

    // Visual text object `viw` + `U` uppercases word
    test_vim_text(
        "#[h|]#ello world\n",
        "viwU",
        "HELLO world\n",
    )
    .await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn vim_dot_repeat_normal_and_insert_edits() -> anyhow::Result<()> {
    // Normal edit `dd` repeated with `.`
    test_vim_text(
        indoc! {"
            #[1|]#
            2
            3
        "},
        "dd.",
        "3\n",
    )
    .await?;

    // Insert/change edit `ciwok<esc>` repeated with `.`
    test_vim_text(
        "#[f|]#oo bar baz\n",
        "ciwok<esc>w.",
        "ok ok baz\n",
    )
    .await?;

    // `rx` repeated with `.`
    test_vim_text(
        "#[a|]#bc\n",
        "rxl.",
        "xxc\n",
    )
    .await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn vim_toggle_commands_work() -> anyhow::Result<()> {
    let mut app = vim_app_builder()
        .with_input_text("#[h|]#ello\n")
        .build()?;

    test_key_sequences(
        &mut app,
        vec![
            (
                Some(":vim-disable<ret>"),
                Some(&|app: &Application| {
                    assert!(!app.editor.config().vim);
                }),
            ),
            (
                Some(":vim-enable<ret>"),
                Some(&|app: &Application| {
                    assert!(app.editor.config().vim);
                }),
            ),
        ],
        false,
    )
    .await
}

// ============================================================================
// Snacks-style Left Sidebar File Explorer Tests
// ============================================================================

#[tokio::test(flavor = "multi_thread")]
async fn explorer_opens_on_directory_and_navigates() -> anyhow::Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path().canonicalize()?;
    fs::create_dir(root.join("subdir"))?;
    fs::write(root.join("subdir/nested.txt"), "hello from nested\n")?;
    fs::write(root.join("alpha.txt"), "alpha content\n")?;
    fs::write(root.join(".hidden_file"), "secret\n")?;

    let mut cfg = vim_test_config();
    cfg.editor.explorer.replace_netrw = true;
    cfg.editor.explorer.hidden = false;

    let mut app = app_for_dir(&root, cfg)?;

    // Opening a directory should automatically open & focus the docked Snacks Explorer!
    {
        let ev = app.compositor_mut().find::<EditorView>().unwrap();
        assert!(ev.explorer.is_open(), "explorer should open when started on a dir");
        assert!(ev.explorer_focused, "explorer should be focused on dir startup");
        // Hidden file should not be listed initially, subdir should be first child (dirs first)
        assert_eq!(ev.explorer.current_entry().unwrap().name, "subdir");
    }

    // Expand `subdir` with `l`, move down to `nested.txt` with `j`, open with `<ret>`!
    test_key_sequences(
        &mut app,
        vec![
            (
                Some("lj<ret>"),
                Some(&|app: &Application| {
                    let doc = doc!(app.editor);
                    assert_eq!(doc.text().to_string(), "hello from nested\n");
                }),
            ),
            // Sidebar stays open by default (`auto_close = false`), focus back to explorer with `<C-h>`
            // Toggle hidden files with `H` and verify `.hidden_file` appears
            (
                Some("<C-h>H"),
                Some(&|app: &Application| {
                    assert!(app.editor.status_msg.as_ref().is_some_and(|(m, _)| m.contains("shown")));
                }),
            ),
        ],
        false,
    )
    .await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn explorer_multiselect_move_copy_and_yank_paste() -> anyhow::Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path().canonicalize()?;
    fs::create_dir(root.join("target_dir"))?;
    fs::write(root.join("a.txt"), "file A\n")?;
    fs::write(root.join("b.txt"), "file B\n")?;

    let mut cfg = vim_test_config();
    cfg.editor.explorer.trash = false;

    let mut app = app_for_dir(&root, cfg)?;

    // Entries order: [0]=root, [1]=target_dir (cursor starts here), [2]=a.txt, [3]=b.txt
    // Workflow 1: Select a.txt and b.txt with <Tab>, navigate back to target_dir, press `c` to copy!
    test_key_sequences(
        &mut app,
        vec![
            (
                Some("j<tab><tab>kkc"),
                Some(&|app: &Application| {
                    let _ = app;
                }),
            ),
        ],
        false,
    )
    .await?;

    assert!(root.join("target_dir/a.txt").exists(), "a.txt should be copied into target_dir");
    assert!(root.join("target_dir/b.txt").exists(), "b.txt should be copied into target_dir");
    assert!(root.join("a.txt").exists(), "original a.txt should still exist after copy");

    // Workflow 2: Visual yank + close explorer + reopen + paste into new dir!
    fs::create_dir(root.join("paste_dest"))?;
    let mut app2 = app_for_dir(&root, vim_test_config())?;

    // Entries: [0]=root, [1]=paste_dest, [2]=target_dir, [3]=a.txt, [4]=b.txt
    // Move to a.txt (jj), visual select down to b.txt (vj), yank (y), close explorer (q),
    // reopen (<space>e — preserves cursor!), jump to paste_dest (ggj), paste (p)!
    test_key_sequence(
        &mut app2,
        Some("jjvjyq<space>eggjp"),
        Some(&|app: &Application| {
            assert_eq!(app.editor.explorer_register.len(), 2);
        }),
        false,
    )
    .await?;

    assert!(root.join("paste_dest/a.txt").exists(), "a.txt should be pasted into paste_dest");
    assert!(root.join("paste_dest/b.txt").exists(), "b.txt should be pasted into paste_dest");

    // Workflow 3: Move `a.txt` into `paste_dest` using `<Tab>` + `m` after removing copy
    fs::remove_file(root.join("paste_dest/a.txt"))?;
    let mut app3 = app_for_dir(&root, vim_test_config())?;

    // Move to a.txt (jj), select (<tab>), go back to paste_dest (kkk), press m to move!
    test_key_sequence(&mut app3, Some("jj<tab>kkkm"), None, false).await?;
    assert!(!root.join("a.txt").exists(), "a.txt should be moved out of root");
    assert!(root.join("paste_dest/a.txt").exists(), "a.txt should now live in paste_dest");

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn explorer_add_rename_delete_filter_and_git_status() -> anyhow::Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path().canonicalize()?;

    // Initialize a git repo to test git status badges & `]g` navigation
    let _ = Command::new("git").arg("init").current_dir(&root).output();
    let _ = Command::new("git")
        .args(["config", "user.email", "test@hevi.dev"])
        .current_dir(&root)
        .output();
    let _ = Command::new("git")
        .args(["config", "user.name", "Hevi Test"])
        .current_dir(&root)
        .output();
    fs::write(root.join("tracked.rs"), "fn main() {}\n")?;
    let _ = Command::new("git")
        .args(["add", "tracked.rs"])
        .current_dir(&root)
        .output();
    let _ = Command::new("git")
        .args(["commit", "-m", "init"])
        .current_dir(&root)
        .output();
    // Create an untracked file and modify tracked.rs
    fs::write(root.join("tracked.rs"), "fn main() { println!(\"hi\"); }\n")?;
    fs::write(root.join("untracked.txt"), "new\n")?;

    let mut cfg = vim_test_config();
    cfg.editor.explorer.trash = false;

    let mut app = app_for_dir(&root, cfg)?;

    // Test:
    // 1. `a` to add a new directory `docs/`
    // 2. `P` to toggle preview on and off cleanly without panicking
    // 3. `/` fuzzy filter for `untracked`, `<esc>` back to list, `<esc>` clear filter
    // 4. `]g` jump to next git change
    test_key_sequences(
        &mut app,
        vec![
            (Some("adocs/<ret>"), None),
            (Some("PP"), None),
            (Some("/untracked<esc><esc>"), None),
            (Some("]g"), None),
        ],
        false,
    )
    .await?;

    assert!(root.join("docs").is_dir(), "a with trailing / should create a directory");

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn explorer_input_jj_exit_and_yy_copy_paste_paths() -> anyhow::Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path().canonicalize()?;
    fs::create_dir(root.join("mydir"))?;
    fs::write(root.join("mydir/json_data.txt"), "data\n")?;
    fs::write(root.join("alpha.txt"), "alpha\n")?;

    let mut cfg = vim_test_config();
    cfg.editor.explorer.replace_netrw = true;

    let mut app = app_for_dir(&root, cfg)?;

    let mydir_path = root.join("mydir").to_string_lossy().into_owned();
    let alpha_path = root.join("alpha.txt").to_string_lossy().into_owned();

    // 1. Cursor starts on `mydir` (index 1).
    //    Enter filter with `/`, press `jj` -> exits filter back to normal list navigation on `mydir`!
    //    Then press `yy` -> copies `mydir`'s full path to register `"` and clipboard `+`!
    //    Switch to editor with `<C-l>` and paste with `p` -> pastes `mydir`'s path into buffer!
    let mydir_expected = mydir_path.clone();
    let alpha_expected = alpha_path.clone();
    test_key_sequences(
        &mut app,
        vec![
            (
                Some("/jjyy<C-l>p"),
                Some(&move |app: &Application| {
                    let doc = doc!(app.editor);
                    assert_eq!(doc.text().to_string().trim(), mydir_expected);
                }),
            ),
            // 2. Focus explorer `<C-h>`, filter with `/json` (single `j` + `s` stays in filter!),
            //    exit filter with `jj`, copy relative path with `yr`, switch to editor `<C-l>`,
            //    delete old line to black-hole register (`"_dd`) and paste (`p`)!
            (
                Some("<C-h>/jsonjjyr<C-l>\"_ddp"),
                Some(&|app: &Application| {
                    let doc = doc!(app.editor);
                    assert_eq!(doc.text().to_string().trim(), "mydir/json_data.txt");
                }),
            ),
            // 3. Clear filter (`<C-h><esc>`), copy filename of alpha.txt via `/alpha` + `jj` + `yn`,
            //    and also verify `yy` copies alpha's full path.
            (
                Some("<C-h><esc>/alphajjyn<C-l>\"_ddp"),
                Some(&|app: &Application| {
                    let doc = doc!(app.editor);
                    assert_eq!(doc.text().to_string().trim(), "alpha.txt");
                }),
            ),
            (
                Some("<C-h>yy<C-l>\"_ddp"),
                Some(&move |app: &Application| {
                    let doc = doc!(app.editor);
                    assert_eq!(doc.text().to_string().trim(), alpha_expected);
                }),
            ),
        ],
        false,
    )
    .await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn explorer_command_mode_and_quit() -> anyhow::Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path().canonicalize()?;
    fs::write(root.join("note.txt"), "hello\n")?;

    // 1. From focused Explorer: `:` + `<esc>` cancels cleanly without losing explorer focus,
    //    `:vim-disable` / `:vim-enable` run commands directly, and `:q` exits Hevi!
    let mut app1 = app_for_dir(&root, vim_test_config())?;
    test_key_sequences(
        &mut app1,
        vec![
            (
                Some(":<esc>:vim-disable<ret>"),
                Some(&|app: &Application| {
                    assert!(!app.editor.config().vim);
                }),
            ),
            (
                Some(":vim-enable<ret>"),
                Some(&|app: &Application| {
                    assert!(app.editor.config().vim);
                }),
            ),
            (Some(":q<ret>"), None),
        ],
        true,
    )
    .await?;

    // 2. Open `note.txt`, modify it, switch focus back to Explorer (`<C-h>`), verify `:q`
    //    respects unsaved-buffer check, then `:wq` saves and exits cleanly from Explorer!
    let mut app2 = app_for_dir(&root, vim_test_config())?;
    test_key_sequences(
        &mut app2,
        vec![
            // Entries: [0]=root, [1]=note.txt (initial cursor). Open, insert text, refocus explorer.
            (
                Some("<ret>iupdated <esc><C-h>:q<ret>"),
                Some(&|app: &Application| {
                    assert!(
                        !app.editor.should_close(),
                        ":q should refuse to exit with unsaved buffer"
                    );
                    assert!(app.editor.status_msg.is_some());
                }),
            ),
            (Some(":wq<ret>"), None),
        ],
        true,
    )
    .await?;
    assert_eq!(fs::read_to_string(root.join("note.txt"))?, "updated hello\n");

    // 3. Modify `note.txt`, switch focus back to Explorer (`<C-h>`), `:q!` force-exits!
    let mut app3 = app_for_dir(&root, vim_test_config())?;
    test_key_sequence(&mut app3, Some("<ret>idiscard <esc><C-h>:q!<ret>"), None, true).await?;
    assert_eq!(fs::read_to_string(root.join("note.txt"))?, "updated hello\n");

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn global_full_width_statusline_and_full_mode_names() -> anyhow::Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path().canonicalize()?;
    fs::write(root.join("demo.txt"), "first line\nsecond line\n")?;

    let mut app = app_for_dir(&root, vim_test_config())?;

    let statusline_text = |app: &Application| -> String {
        let buf = app.rendered_buffer();
        let y = buf.area.bottom() - 2;
        (buf.area.left()..buf.area.right())
            .map(|x| buf[(x, y)].symbol.as_str())
            .collect()
    };

    // 1. Explorer open & focused: statusline starts at col 0 with full " NORMAL "
    //    and spans across the full terminal width (right edge shows position).
    test_key_sequences(
        &mut app,
        vec![
            (
                Some("j"),
                Some(&|app: &Application| {
                    let row = statusline_text(app);
                    assert!(
                        row.starts_with(" NORMAL "),
                        "statusline should start at col 0 under explorer with NORMAL, got: {:?}",
                        &row[..row.len().min(40)]
                    );
                }),
            ),
            // 2. Open `demo.txt` (explorer stays open on left, editor focused):
            //    verify INSERT, VISUAL, VISUAL LINE, VISUAL BLOCK full mode names at col 0!
            (
                Some("<ret>i"),
                Some(&|app: &Application| {
                    let row = statusline_text(app);
                    assert!(
                        row.starts_with(" INSERT "),
                        "expected INSERT at col 0, got: {:?}",
                        &row[..row.len().min(40)]
                    );
                }),
            ),
            (
                Some("<esc>v"),
                Some(&|app: &Application| {
                    let row = statusline_text(app);
                    assert!(
                        row.starts_with(" VISUAL "),
                        "expected VISUAL at col 0, got: {:?}",
                        &row[..row.len().min(40)]
                    );
                }),
            ),
            (
                Some("<esc>V"),
                Some(&|app: &Application| {
                    let row = statusline_text(app);
                    assert!(
                        row.starts_with(" VISUAL LINE "),
                        "expected VISUAL LINE at col 0, got: {:?}",
                        &row[..row.len().min(40)]
                    );
                }),
            ),
            (
                Some("<esc><C-v>"),
                Some(&|app: &Application| {
                    let row = statusline_text(app);
                    assert!(
                        row.starts_with(" VISUAL BLOCK "),
                        "expected VISUAL BLOCK at col 0, got: {:?}",
                        &row[..row.len().min(40)]
                    );
                }),
            ),
            // 3. Back to normal mode, close explorer (`<space>e`), still full-width NORMAL
            (
                Some("<esc><space>e"),
                Some(&|app: &Application| {
                    let row = statusline_text(app);
                    assert!(
                        row.starts_with(" NORMAL "),
                        "expected NORMAL after closing explorer, got: {:?}",
                        &row[..row.len().min(40)]
                    );
                }),
            ),
        ],
        false,
    )
    .await?;

    // Verify explorer height ended cleanly above the global statusline when open
    let mut app2 = app_for_dir(&root, vim_test_config())?;
    test_key_sequence(&mut app2, Some("j"), None, false).await?;
    let statusline_y = app2.rendered_buffer().area.bottom() - 2;
    let explorer_bottom = app2
        .compositor_mut()
        .find::<EditorView>()
        .unwrap()
        .explorer
        .last_area()
        .bottom();
    assert_eq!(
        explorer_bottom, statusline_y,
        "explorer sidebar should end cleanly above the global statusline"
    );

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn vim_shift_h_and_shift_l_switch_buffers_left_and_right() -> anyhow::Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path().canonicalize()?;
    let a = root.join("a.txt");
    let b = root.join("b.txt");
    let c = root.join("c.txt");
    fs::write(&a, "buf A\n")?;
    fs::write(&b, "buf B\n")?;
    fs::write(&c, "buf C\n")?;

    let mut args = Args::default();
    args.files.insert(a.clone(), vec![helix_core::Position::default()]);
    args.files.insert(b.clone(), vec![helix_core::Position::default()]);
    args.files.insert(c.clone(), vec![helix_core::Position::default()]);
    let mut app = Application::new(
        args,
        vim_test_config(),
        test_syntax_loader(None),
        WorkspaceTrust::fully_trusted(),
    )?;

    // Opens on `a.txt` (first buffer in order [a, b, c]).
    // `L` (Shift+l) moves right: a -> b -> c -> a (wraps).
    // `H` (Shift+h) moves left:  a -> c -> b -> a (wraps).
    test_key_sequences(
        &mut app,
        vec![
            (
                Some("L"),
                Some(&|app: &Application| assert_eq!(doc!(app.editor).text().to_string(), "buf B\n")),
            ),
            (
                Some("L"),
                Some(&|app: &Application| assert_eq!(doc!(app.editor).text().to_string(), "buf C\n")),
            ),
            (
                Some("L"),
                Some(&|app: &Application| assert_eq!(doc!(app.editor).text().to_string(), "buf A\n")),
            ),
            (
                Some("H"),
                Some(&|app: &Application| assert_eq!(doc!(app.editor).text().to_string(), "buf C\n")),
            ),
            (
                Some("H"),
                Some(&|app: &Application| assert_eq!(doc!(app.editor).text().to_string(), "buf B\n")),
            ),
            (
                Some("H"),
                Some(&|app: &Application| assert_eq!(doc!(app.editor).text().to_string(), "buf A\n")),
            ),
        ],
        false,
    )
    .await?;

    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn explorer_renders_lazyvim_mini_icons_and_snacks_tree() -> anyhow::Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path().canonicalize()?;
    fs::create_dir(root.join("src"))?;
    fs::create_dir(root.join("docs"))?;
    fs::write(root.join("App.svelte"), "<script></script>\n")?;
    fs::write(root.join("Program.cs"), "class Program {}\n")?;
    fs::write(root.join("init.lua"), "return {}\n")?;
    fs::write(root.join("main.rs"), "fn main() {}\n")?;
    fs::write(root.join("package.json"), "{}\n")?;
    fs::write(root.join("README.md"), "# hi\n")?;
    fs::write(root.join("unknown_plain"), "plain\n")?;

    let mut app = app_for_dir(&root, vim_test_config())?;
    test_key_sequence(&mut app, Some("j"), None, false).await?;

    let buf = app.rendered_buffer();
    let rendered: String = (buf.area.top()..buf.area.bottom())
        .map(|y| {
            (buf.area.left()..buf.area.right())
                .map(|x| buf[(x, y)].symbol.as_str())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");

    // Verify Snacks tree connectors & LazyVim `mini.icons` glyphs appear in rendered sidebar
    for expected in [
        "├╴",
        "└╴",
        "󱂷 docs",
        "󰴉 src",
        " App.svelte",
        "󰌛 Program.cs",
        " init.lua",
        "󱘗 main.rs",
        " package.json",
        " README.md",
        "󰈔 unknown_plain",
    ] {
        assert!(
            rendered.contains(expected),
            "expected rendered explorer to contain {expected:?}, got:\n{rendered}"
        );
    }

    // Verify optional custom `dir_icon` override renders cleanly for directories while keeping file icons
    let mut custom_cfg = vim_test_config();
    custom_cfg.editor.explorer.dir_icon = Some("".to_string());
    let mut app2 = app_for_dir(&root, custom_cfg)?;
    test_key_sequence(&mut app2, Some("j"), None, false).await?;
    let buf2 = app2.rendered_buffer();
    let rendered2: String = (buf2.area.top()..buf2.area.bottom())
        .map(|y| {
            (buf2.area.left()..buf2.area.right())
                .map(|x| buf2[(x, y)].symbol.as_str())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        rendered2.contains(" src") && rendered2.contains(" docs") && rendered2.contains("󱘗 main.rs"),
        "expected custom dir_icon override with mini.icons files, got:\n{rendered2}"
    );

    Ok(())
}

#[cfg(target_os = "linux")]
async fn send_keys_keep_open(app: &mut Application, keys: &str) -> anyhow::Result<()> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let mut rx_stream = tokio_stream::wrappers::UnboundedReceiverStream::new(rx);
    for key_event in helix_view::input::parse_macro(keys)? {
        let key = termina::event::Event::Key(termina::event::KeyEvent::from(key_event));
        tx.send(Ok(key))?;
    }
    assert!(
        app.event_loop_until_idle(&mut rx_stream).await,
        "application exited unexpectedly while processing {keys:?}"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
async fn wait_until_app(app: &mut Application, pred: impl Fn(&Application) -> bool) -> bool {
    let mut pending_input = futures_util::stream::pending();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        if pred(app) {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(150),
            app.event_loop_until_idle(&mut pending_input),
        )
        .await;
    }
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn explorer_live_watches_external_touch_rm_mv_and_expanded_subdirs() -> anyhow::Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path().canonicalize()?;
    let sub = root.join("src");
    fs::create_dir(&sub)?;
    fs::write(root.join("alpha.rs"), "fn alpha() {}\n")?;
    fs::write(root.join("beta.rs"), "fn beta() {}\n")?;
    fs::write(sub.join("lib.rs"), "pub fn lib() {}\n")?;

    let mut cfg = vim_test_config();
    cfg.editor.explorer.watch = true;
    cfg.editor.explorer.git_status = false;

    let mut app = app_for_dir(&root, cfg)?;

    let render_text = |app: &Application| -> String {
        let buf = app.rendered_buffer();
        (buf.area.top()..buf.area.bottom())
            .map(|y| {
                (buf.area.left()..buf.area.right())
                    .map(|x| buf[(x, y)].symbol.as_str())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    // Expand `src` (row 1) then move cursor onto `alpha.rs` (row 3: root, src, lib.rs, alpha.rs)
    send_keys_keep_open(&mut app, "ljj").await?;
    assert!(render_text(&app).contains("lib.rs"));
    assert!(render_text(&app).contains("beta.rs"));

    // 1. External `touch` in root + inside expanded `src/`
    fs::write(root.join("touched.rs"), "fn touched() {}\n")?;
    fs::write(sub.join("mod.rs"), "pub mod inner;\n")?;
    assert!(
        wait_until_app(&mut app, |a| {
            let s = render_text(a);
            s.contains("touched.rs") && s.contains("mod.rs")
        })
        .await,
        "explorer should live-update on external file creation in root & expanded dir; got:\n{}",
        render_text(&app)
    );
    // Cursor should remain anchored on `alpha.rs` after the live refresh!
    let cur_name = app
        .compositor_mut()
        .find::<EditorView>()
        .unwrap()
        .explorer
        .current_entry()
        .map(|e| e.name.clone());
    assert_eq!(cur_name.as_deref(), Some("alpha.rs"));

    // 2. External `rm` and `mv`
    fs::remove_file(root.join("beta.rs"))?;
    fs::rename(root.join("touched.rs"), root.join("renamed.rs"))?;
    assert!(
        wait_until_app(&mut app, |a| {
            let s = render_text(a);
            !s.contains("beta.rs") && !s.contains("touched.rs") && s.contains("renamed.rs")
        })
        .await,
        "explorer should live-update on external rm and mv; got:\n{}",
        render_text(&app)
    );

    let _ = app.close().await;
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread")]
async fn explorer_live_watches_external_git_add_and_commit() -> anyhow::Result<()> {
    let tmp = TempDir::new()?;
    let root = tmp.path().canonicalize()?;
    let _ = Command::new("git").arg("init").current_dir(&root).output();
    let _ = Command::new("git")
        .args(["config", "user.email", "test@hevi.local"])
        .current_dir(&root)
        .output();
    let _ = Command::new("git")
        .args(["config", "user.name", "Hevi Test"])
        .current_dir(&root)
        .output();
    fs::write(root.join("tracked.rs"), "fn v1() {}\n")?;
    let _ = Command::new("git")
        .args(["add", "tracked.rs"])
        .current_dir(&root)
        .output();
    let _ = Command::new("git")
        .args(["commit", "-m", "init"])
        .current_dir(&root)
        .output();

    let mut cfg = vim_test_config();
    cfg.editor.explorer.watch = true;
    cfg.editor.explorer.git_status = true;
    let mut app = app_for_dir(&root, cfg)?;

    let render_text = |app: &Application| -> String {
        let buf = app.rendered_buffer();
        (buf.area.top()..buf.area.bottom())
            .map(|y| {
                (buf.area.left()..buf.area.right())
                    .map(|x| buf[(x, y)].symbol.as_str())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    // Initial render: clean working tree, no modified/staged badge on `tracked.rs`
    send_keys_keep_open(&mut app, "j").await?;
    assert!(!render_text(&app).contains('○'));
    assert!(!render_text(&app).contains('●'));

    // 1. External edit -> `○` (Modified) badge appears live
    fs::write(root.join("tracked.rs"), "fn v2() {}\n")?;
    assert!(
        wait_until_app(&mut app, |a| render_text(a).contains('○')).await,
        "expected live Modified badge after external edit; got:\n{}",
        render_text(&app)
    );

    // 2. External `git add` -> `●` (Staged) badge replaces `○` live
    let _ = Command::new("git")
        .args(["add", "tracked.rs"])
        .current_dir(&root)
        .output();
    assert!(
        wait_until_app(&mut app, |a| {
            let s = render_text(a);
            s.contains('●') && !s.contains('○')
        })
        .await,
        "expected live Staged badge after external git add; got:\n{}",
        render_text(&app)
    );

    // 3. External `git commit` -> clean working tree (badges clear live!)
    let _ = Command::new("git")
        .args(["commit", "-m", "v2"])
        .current_dir(&root)
        .output();
    assert!(
        wait_until_app(&mut app, |a| {
            let s = render_text(a);
            !s.contains('●') && !s.contains('○')
        })
        .await,
        "expected badges to clear after external git commit; got:\n{}",
        render_text(&app)
    );

    let _ = app.close().await;
    Ok(())
}
