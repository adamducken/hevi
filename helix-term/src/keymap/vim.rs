//! Default Vim-style keymap for Hevi (`editor.vim = true`).
//!
//! Combines standard Vim/Neovim verb-noun editing & navigation with Helix's
//! native LSP/picker/multi-cursor features and LazyVim's `<space>e` Snacks Explorer.

use std::collections::HashMap;

use super::macros::keymap;
use super::{KeyTrie, Mode};
use helix_core::hashmap;

pub fn default() -> HashMap<Mode, KeyTrie> {
    let normal = keymap!({ "Normal mode (Vim)"
        // Basic motions
        "h" | "left" => vim_move_char_left,
        "j" | "down" => vim_move_line_down,
        "k" | "up" => vim_move_line_up,
        "l" | "right" => vim_move_char_right,

        // Word motions
        "w" => vim_move_next_word_start,
        "W" => vim_move_next_long_word_start,
        "e" => vim_move_next_word_end,
        "E" => vim_move_next_long_word_end,
        "b" => vim_move_prev_word_start,
        "B" => vim_move_prev_long_word_start,

        // Line / file / screen motions
        "0" | "home" => vim_goto_line_start,
        "^" | "_" => vim_goto_first_nonwhitespace,
        "$" | "end" => vim_goto_line_end,
        "G" => vim_goto_last_line,
        "%" => vim_match_brackets,
        "{" => vim_goto_prev_paragraph,
        "}" => vim_goto_next_paragraph,
        // Buffer switching (LazyVim-style: Shift+h = left/prev buffer, Shift+l = right/next buffer)
        "H" => goto_previous_buffer,
        "M" => vim_goto_window_center,
        "L" => goto_next_buffer,

        // Character find / till on current line
        "f" => vim_find_next_char,
        "F" => vim_find_prev_char,
        "t" => vim_till_next_char,
        "T" => vim_till_prev_char,
        ";" => vim_repeat_find,
        "," => vim_repeat_find_reverse,

        // Visual modes
        "v" => vim_visual_mode,
        "V" => vim_visual_line_mode,
        "C-v" => vim_visual_block_mode,

        // Operators (verb-noun)
        "d" => vim_operator_delete,
        "D" => vim_delete_to_line_end,
        "c" => vim_operator_change,
        "C" => vim_change_to_line_end,
        "y" => vim_operator_yank,
        "Y" => vim_yank_to_line_end,
        ">" => vim_operator_indent,
        "<" => vim_operator_unindent,
        "=" => vim_operator_format,

        // Direct Vim edits
        "x" => vim_delete_char,
        "X" => vim_delete_char_before,
        "s" => vim_substitute_char,
        "S" => vim_substitute_line,
        "r" => vim_replace_char,
        "~" => vim_toggle_char_case,
        "J" => vim_join_lines,
        "p" => vim_paste_after,
        "P" => vim_paste_before,

        // Insert mode entries
        "i" => insert_mode,
        "I" => vim_insert_at_line_start,
        "a" => vim_append_mode,
        "A" => vim_insert_at_line_end,
        "o" => open_below,
        "O" => open_above,

        // Undo / Redo
        "u" => vim_undo,
        "C-r" => vim_redo,
        "A-u" => earlier,
        "A-U" => later,

        // Search
        "/" => search,
        "?" => rsearch,
        "n" => vim_search_next,
        "N" => vim_search_prev,
        "*" => vim_search_word_forward,
        "#" => vim_search_word_backward,

        // Registers & Macros
        "\"" => select_register,
        "q" => vim_record_macro,
        "@" => vim_replay_macro,

        // LSP hover (Neovim / LazyVim style)
        "K" => hover,

        // Goto & g-prefixed operators/motions
        "g" => { "Goto / g-operators"
            "g" => vim_goto_file_start,
            "e" => vim_move_prev_word_end,
            "E" => vim_move_prev_long_word_end,
            "c" => vim_operator_comment,
            "u" => vim_operator_lowercase,
            "U" => vim_operator_uppercase,
            "~" => vim_operator_toggle_case,
            "|" => goto_column,
            "f" => goto_file,
            "d" => goto_definition,
            "D" => goto_declaration,
            "y" => goto_type_definition,
            "r" => goto_reference,
            "i" => goto_implementation,
            "a" => goto_last_accessed_file,
            "m" => goto_last_modified_file,
            "n" => goto_next_buffer,
            "p" => goto_previous_buffer,
            "." => goto_last_modification,
            "w" => goto_word,
        },

        // Bracket navigation ([ / ])
        "[" => { "Previous"
            "d" => goto_prev_diag,
            "D" => goto_first_diag,
            "g" => goto_prev_change,
            "G" => goto_first_change,
            "c" => goto_prev_change,
            "b" => goto_previous_buffer,
            "f" => goto_prev_function,
            "t" => goto_prev_class,
            "a" => goto_prev_parameter,
            "e" => goto_prev_entry,
            "T" => goto_prev_test,
            "p" => goto_prev_paragraph,
            "x" => goto_prev_xml_element,
            "space" => add_newline_above,
        },
        "]" => { "Next"
            "d" => goto_next_diag,
            "D" => goto_last_diag,
            "g" => goto_next_change,
            "G" => goto_last_change,
            "c" => goto_next_change,
            "b" => goto_next_buffer,
            "f" => goto_next_function,
            "t" => goto_next_class,
            "a" => goto_next_parameter,
            "e" => goto_next_entry,
            "T" => goto_next_test,
            "p" => goto_next_paragraph,
            "x" => goto_next_xml_element,
            "space" => add_newline_below,
        },

        // Helix surround / match still available via `gs` or `m`? Keep `m` as Match/Surround
        "m" => { "Match / Surround"
            "m" => vim_match_brackets,
            "s" => surround_add,
            "r" => surround_replace,
            "d" => surround_delete,
            "a" => select_textobject_around,
            "i" => select_textobject_inner,
        },

        // Helix multi-cursor superpowers kept accessible via Alt bindings
        "A-c" => copy_selection_on_next_line,
        "A-C" => copy_selection_on_prev_line,
        "A-s" => split_selection_on_newline,
        "A-o" | "A-up" => expand_selection,
        "A-i" | "A-down" => shrink_selection,
        "A-n" | "A-right" => select_next_sibling,
        "A-p" | "A-left" => select_prev_sibling,
        "A-," => remove_primary_selection,

        // View & Scroll
        "C-b" | "pageup" => page_up,
        "C-f" | "pagedown" => page_down,
        "C-u" => page_cursor_half_up,
        "C-d" => page_cursor_half_down,
        "C-e" => scroll_down,
        "C-y" => scroll_up,
        "z" => { "View"
            "z" | "c" => align_view_center,
            "t" => align_view_top,
            "b" => align_view_bottom,
            "m" => align_view_middle,
            "k" | "up" => scroll_up,
            "j" | "down" => scroll_down,
        },
        "Z" => { "Quit / Save"
            "Z" => vim_save_and_quit,
            "Q" => vim_force_quit,
        },

        // Window navigation (LazyVim C-h/j/k/l + standard Vim C-w)
        "C-h" => vim_jump_view_left,
        "C-j" => jump_view_down,
        "C-k" => jump_view_up,
        "C-l" => vim_jump_view_right,
        "C-w" => { "Window"
            "C-w" | "w" => rotate_view,
            "C-s" | "s" => hsplit,
            "C-v" | "v" => vsplit,
            "C-t" | "t" => transpose_view,
            "f" => goto_file_hsplit,
            "F" => goto_file_vsplit,
            "C-q" | "q" => wclose,
            "C-o" | "o" => wonly,
            "C-h" | "h" | "left" => vim_jump_view_left,
            "C-j" | "j" | "down" => jump_view_down,
            "C-k" | "k" | "up" => jump_view_up,
            "C-l" | "l" | "right" => vim_jump_view_right,
            "L" => swap_view_right,
            "K" => swap_view_up,
            "H" => swap_view_left,
            "J" => swap_view_down,
            "n" => { "New split scratch buffer"
                "C-s" | "s" => hsplit_new,
                "C-v" | "v" => vsplit_new,
            },
        },

        // Jumplist & misc
        "C-i" | "tab" => jump_forward,
        "C-o" => jump_backward,
        "C-a" => increment,
        "C-x" => decrement,
        "C-z" => suspend,
        ":" => command_mode,
        "esc" => vim_normal_mode,

        // Leader (<space>) — Helix pickers/LSP + LazyVim Snacks Explorer
        "space" => { "Space"
            "e" => snacks_explorer_toggle,
            "E" => snacks_explorer_open_cwd,
            "." => snacks_explorer_reveal,
            "f" => file_picker,
            "F" => file_picker_in_current_directory,
            "b" => buffer_picker,
            "j" => jumplist_picker,
            "s" => lsp_or_syntax_symbol_picker,
            "S" => lsp_or_syntax_workspace_symbol_picker,
            "d" => diagnostics_picker,
            "D" => workspace_diagnostics_picker,
            "g" => changed_file_picker,
            "a" => code_action,
            "'" => last_picker,
            "G" => { "Debug (experimental)" sticky=true
                "l" => dap_launch,
                "r" => dap_restart,
                "b" => dap_toggle_breakpoint,
                "c" => dap_continue,
                "h" => dap_pause,
                "i" => dap_step_in,
                "o" => dap_step_out,
                "n" => dap_next,
                "v" => dap_variables,
                "t" => dap_terminate,
                "C-c" => dap_edit_condition,
                "C-l" => dap_edit_log,
                "s" => { "Switch"
                    "t" => dap_switch_thread,
                    "f" => dap_switch_stack_frame,
                },
                "e" => dap_enable_exceptions,
                "E" => dap_disable_exceptions,
            },
            "w" => { "Window"
                "C-w" | "w" => rotate_view,
                "C-s" | "s" => hsplit,
                "C-v" | "v" => vsplit,
                "C-t" | "t" => transpose_view,
                "f" => goto_file_hsplit,
                "F" => goto_file_vsplit,
                "C-q" | "q" => wclose,
                "C-o" | "o" => wonly,
                "C-h" | "h" | "left" => vim_jump_view_left,
                "C-j" | "j" | "down" => jump_view_down,
                "C-k" | "k" | "up" => jump_view_up,
                "C-l" | "l" | "right" => vim_jump_view_right,
                "H" => swap_view_left,
                "J" => swap_view_down,
                "K" => swap_view_up,
                "L" => swap_view_right,
            },
            "y" => yank_to_clipboard,
            "Y" => yank_main_selection_to_clipboard,
            "p" => paste_clipboard_after,
            "P" => paste_clipboard_before,
            "R" => replace_selections_with_clipboard,
            "/" => global_search,
            "k" => hover,
            "r" => rename_symbol,
            "h" => select_references_to_symbol_under_cursor,
            "c" => toggle_comments,
            "C" => toggle_block_comments,
            "A-c" => toggle_line_comments,
            "?" => command_palette,
        },
    });

    // Visual / Visual-Line / Visual-Block mode (Mode::Select)
    let mut select = normal.clone();
    select.merge_nodes(keymap!({ "Visual mode (Vim)"
        "v" => vim_visual_mode,
        "V" => vim_visual_line_mode,
        "C-v" => vim_visual_block_mode,
        "esc" => vim_normal_mode,
        "H" => vim_goto_window_top,
        "L" => vim_goto_window_bottom,

        // Text objects in Visual mode (`viw`, `va"`, `vi{`, etc.)
        "i" => vim_visual_textobject_inner,
        "a" => vim_visual_textobject_around,

        // Visual-Block / multi-cursor insert at start/end of selection
        "I" => vim_insert_at_line_start,
        "A" => vim_insert_at_line_end,

        // Flip selection ends
        "o" => vim_flip_selection,

        // Case conversion directly in Visual mode
        "u" => vim_operator_lowercase,
        "U" => vim_operator_uppercase,
        "~" => vim_operator_toggle_case,

        // Operators act immediately on selection
        "d" | "x" => vim_operator_delete,
        "c" | "s" => vim_operator_change,
        "y" => vim_operator_yank,
        ">" => vim_operator_indent,
        "<" => vim_operator_unindent,
        "=" => vim_operator_format,
        "p" => vim_paste_after,
        "P" => vim_paste_before,
        "r" => vim_replace_char,
        "J" => vim_join_lines,
        "g" => { "Visual g"
            "g" => vim_goto_file_start,
            "e" => vim_move_prev_word_end,
            "E" => vim_move_prev_long_word_end,
            "c" => vim_operator_comment,
        },
    }));

    let insert = keymap!({ "Insert mode (Vim)"
        "esc" => vim_normal_mode,
        "C-[" => vim_normal_mode,

        "C-s" => commit_undo_checkpoint,
        "C-x" => completion,
        "C-r" => insert_register,

        "C-w" | "A-backspace" => delete_word_backward,
        "A-d" | "A-del" => delete_word_forward,
        "C-u" => kill_to_line_start,
        "C-k" => kill_to_line_end,
        "C-h" | "backspace" | "S-backspace" => delete_char_backward,
        "C-d" | "del" => delete_char_forward,
        "C-j" | "ret" => insert_newline,
        "tab" => insert_tab,
        "S-tab" => unindent,

        "up" => move_visual_line_up,
        "down" => move_visual_line_down,
        "left" => move_char_left,
        "right" => move_char_right,
        "pageup" => page_up,
        "pagedown" => page_down,
        "home" => goto_line_start,
        "end" => goto_line_end_newline,
    });

    hashmap!(
        Mode::Normal => normal,
        Mode::Select => select,
        Mode::Insert => insert,
    )
}
