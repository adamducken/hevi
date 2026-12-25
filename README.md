# Hevi

**Hevi** is a fork of [Helix](https://github.com/helix-editor/helix) that combines Helix's native speed, tree-sitter syntax engine, and built-in LSP with:

1. **Vim keybindings & verb-noun editing** (enabled by default, toggleable at runtime)
2. **A docked `snacks.nvim`-style file explorer sidebar** on the left side

---

## Features added on top of Helix

Yank commands copy to the system clipboard and the requested editor register. Hevi detects `wl-copy`/`wl-paste` on Wayland or `xclip`/`xsel` on X11. The black-hole register (`"_`) discards yanks.

### Vim Mode (`editor.vim = true`)
- **Verb-noun operators with pre- and post-operator counts**: `d`, `c`, `y`, `>`, `<`, `=`, `gc` (comments), `gu`, `gU`, `g~` (e.g. `dd`, `2dd`, `dw`, `d2w`, `cw`, `cc`, `ciw`, `ci"`, `da(`, `dj`, `dgg`, `dG`, `dfx`, `dt)`, `d%`, `gcc`, `D`, `C`, `Y`, `S`).
- **True Vim single-cursor motions**: `h/j/k/l`, `w/W/e/E/b/B/ge/gE`, `0/^/$`, `gg/G`, line-local `f/F/t/T` with `;`/`,`, `%`, `{`/`}`, `H/M/L`, `*`/`#`/`n`/`N`.
- **Visual modes**: `v` (`VIS`), `V` (`V-LINE`), `<C-v>` (`V-BLOCK` with multi-cursor `I`/`A`), plus `i<obj>` / `a<obj>` text objects (`viw`, `va"`, `vi{`, `vaf`, etc.).
- **Direct edits & `.` repeat**: `x`/`X`, `s`/`S`, `r`, `~`, `J`, `u`/`<C-r>`, linewise & charwise `p`/`P`, `q<reg>`/`@<reg>`, `ZZ`/`ZQ`, `K` hover, `<C-h/j/k/l>` window navigation (seamlessly crossing into and out of the Explorer sidebar), and `.` dot-repeat for both normal-mode and insert/change edits.
- **Runtime toggle**: `:vim-enable`, `:vim-disable`, `:vim-toggle` (aliases `:evil-enable`, `:evil-disable`, `:evil-toggle`), or set `vim = false` (alias `evil = false`) under `[editor]` to fall back to stock Helix bindings.

### Docked Snacks-style File Explorer (`[editor.explorer]`)
- **Left sidebar layout** with a rounded `Explorer` fuzzy filter box (`>` prompt + `N/M` match counter), Snacks-style box-drawing tree lines (`│ `, `├╴`, `└╴`), full LazyVim `mini.icons` + `snacks.nvim` Nerd Font v3 file/directory icon pack with theme-aware colors, full-row cursor highlight with left accent bar, live git status & LSP diagnostics badges (aggregated up to parent directories), live OS-native filesystem watching (`inotify` on Linux, watching only expanded directories + `.git` state with debounced off-UI-thread git refresh), and mouse click/scroll support.
- **Opens automatically** when launching `hevi <dir>` or running `:open <dir>` (`replace-netrw = true`).
- **Commands & triggers**: `<Space>e` (toggle sidebar), `<Space>E` (toggle at current buffer dir), `<Space>.` / `:explorer-reveal` (reveal current file), `<C-h>` / `<C-l>` (switch focus between Explorer and editor splits).
- **Navigation**: `j`/`k`, `gg`/`G`, `<C-d>`/`<C-u>`, `<CR>`/`l` (open file or toggle dir), `<S-CR>`/`<C-v>` (vsplit), `<C-s>` (hsplit), `h` (close dir or jump to parent), `<BS>` (up one dir), `.` (focus dir as root), `H` (toggle hidden), `I` (toggle gitignored), `Z` (close all dirs), `u` (refresh), `/` or `i` (fuzzy filter — press `jj` or `<Esc>` to return to normal list navigation), `q` (close), `?` (help popup).
- **Selection & File Operations**:
  - `<Tab>` multi-select and `v`/`V` visual selection
  - `m` move selected files to current dir (or rename single file)
  - `c` copy selected files to current dir (or copy single file to new name)
  - `r` rename (with Helix LSP `willRename`/`didRename` & buffer tracking)
  - `a` add file or directory (end with `/` for directories)
  - `y` / `yy` copy full paths, `yr` copies relative paths, and `yn` copies filenames to the system clipboard and default register
  - `y` / `p` persistent file yank/paste register across explorer sessions
  - `d` delete with confirmation (uses system trash by default)
  - `o` open with system application
- **Quick Actions & Jumps**: `<Space>/` ripgrep search in current directory, `<C-t>` open terminal in dir, `<C-c>` cd to dir, `P` toggle live syntax-highlighted preview, `]g`/`[g` next/prev git change, `]d`/`[d`, `]e`/`[e`, `]w`/`[w` next/prev diagnostics.

---

## Configuration (`~/.config/helix/config.toml`)

```toml
[editor]
vim = true # alias: evil = true

[editor.explorer]
position = "left"    # "left" or "right"
width = 36
hidden = false
ignored = false
git-status = true
diagnostics = true
trash = true
replace-netrw = true
auto-close = false
follow-file = true
watch = true
icons = true
# Optional uniform directory icon overrides (e.g. Yazi-style folders):
# dir-icon = ""
# dir-open-icon = ""
```

---

## Build & Install

```bash
cargo install --path helix-term --locked
ln -sfn "$PWD/runtime" ~/.config/helix/runtime
```

Then run:

```bash
hevi .        # open directory with the Explorer sidebar focused
hevi file.rs  # open file directly (<Space>e toggles the Explorer)
```

---

## Upstream

Hevi is forked from [helix-editor/helix](https://github.com/helix-editor/helix) and tracks upstream Helix under MPL-2.0. See [Helix documentation](https://docs.helix-editor.com/) for core editor features, LSP setup, themes, and language configuration.
