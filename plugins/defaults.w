provide preview-statusline diff-statusline

require "zess/keys"
require "zess/config"
require "zess/status"

register-key-scope "global" "Global"
register-key-scope "text" "Text"
register-key-scope "lsp-definition" "Language Server"
register-key-scope "data" "Items"
register-key-scope "filter-list" "List filtering"
register-key-scope "diff" "Diff"
register-key-scope "diff-text" "Diff text"
register-key-scope "diff-formatted" "Externally formatted diff"
register-key-scope "preview" "Preview"
register-key-scope "preview-source" "Preview source"
register-key-scope "preview-rows" "Preview rows"
register-key-scope "help" "Help"
register-key-scope "minibuffer" "Prompt"
register-key-scope "session-manager" "Session Manager"
register-key-scope "stack-manager" "Stack Manager"

configure
  aliases
    "sm" "stack.open-manager"

  keys global (normal select)
    ":" "command-prompt"
    ("space" "?") "help"
    ("space" "e") "files"
    ("space" "/") "workspace.search.open"
  keys text (normal select)
    ("space" "s") "outline"
    ("space" "o") "outline"
  keys global (normal select)
    ("space" "g" "g") "git.sidebar"
    ("space" "m") "session.manager.open"
for-each
  lambda : binding
    match binding
      : list key command
        begin
          configure
            keys global (normal select)
              ("C-w" ,key) command
              ("space" "w" ,key) command
  list
    list "v" "vs"
    list "C-v" "vs"
    list "s" "sp"
    list "C-s" "sp"
    list "w" "focus-next"
    list "C-w" "focus-next"
    list "q" "q"
    list "h" "focus-left"
    list "C-h" "focus-left"
    list "j" "focus-down"
    list "C-j" "focus-down"
    list "k" "focus-up"
    list "C-k" "focus-up"
    list "l" "focus-right"
    list "C-l" "focus-right"
configure
  keys text (normal select)
    "h" "move-left"
    "Left" "move-left"
    "j" "move-down"
    "Down" "move-down"
    "k" "move-up"
    "Up" "move-up"
    "l" "move-right"
    "Right" "move-right"
    "w" "move-word-start-forward"
    "b" "move-word-start-backward"
    "e" "move-word-end-forward"
    "W" "move-long-word-start-forward"
    "B" "move-long-word-start-backward"
    "E" "move-long-word-end-forward"
    "^" "goto-first-nonwhitespace"
    "$" "goto-line-end"
    "C-u" "page-half-up"
    "C-d" "page-half-down"
    "v" "select-mode"
    "x" "select-lines"
    "X" "extend-lines"
    "i" "insert"
    "a" "append"
    "I" "insert-line-start"
    "A" "append-line-end"
    "o" "open-below"
    "O" "open-above"
    ("[" "p") "goto-previous-paragraph"
    ("]" "p") "goto-next-paragraph"
    ("[" "space") "add-newline-above"
    ("]" "space") "add-newline-below"
    "d" "delete"
    "c" "change"
    "A-d" "delete-without-yank"
    "A-c" "change-without-yank"
    "J" "join"
    "A-J" "join-select-space"
    ">" "indent"
    "<" "unindent"
    "~" "switch-case"
    "`" "lowercase"
    "A-`" "uppercase"
    "y" "yank"
    ("space" "y") "yank-to-clipboard"
    ("C-y" "s") "copy-symbol-name"
    ("C-y" "p") "copy-relative-path"
    ("C-y" "l") "copy-location"
    "p" "paste-after"
    "P" "paste-before"
    "R" "replace-with-yank"
    "u" "undo"
    "." "repeat-insert"
    "U" "redo"
    "C-r" "redo"
    "s" "select-regex"
    "S" "split-regex"
    "A-s" "split-lines"
    "A--" "merge-selections"
    "A-o" "expand-selection"
    ("[" "f") "goto-previous-function"
    ("]" "f") "goto-next-function"
    ("[" "t") "goto-previous-class"
    ("]" "t") "goto-next-class"
    ("[" "a") "goto-previous-parameter"
    ("]" "a") "goto-next-parameter"
    ("[" "c") "goto-previous-comment"
    ("]" "c") "goto-next-comment"
    ("[" "e") "goto-previous-entry"
    ("]" "e") "goto-next-entry"
    ("[" "T") "goto-previous-test"
    ("]" "T") "goto-next-test"
    ("[" "x") "goto-previous-xml-element"
    ("]" "x") "goto-next-xml-element"
    "/" "search-forward"
    "?" "search-backward"
    "n" "search-next"
    "N" "search-previous"
    ";" "collapse-selection"
    "A-;" "flip-selections"
    "," "keep-primary"
    "%" "select-all"
    "C" "copy-selection-down"
    "f" "find-forward"
    "F" "find-backward"
    "t" "till-forward"
    "T" "till-backward"
    "r" "replace-character"
    "\"" "select-register"
    ("g" "g") "goto-file-start"
    ("g" "e") "goto-file-end"
    ("g" "h") "goto-line-start"
    ("g" "l") "goto-line-end"
    ("g" "s") "goto-first-nonwhitespace"
    ("g" "w") "goto-word"
    ("g" "f") "goto-file"
  keys lsp-definition (normal select)
    ("g" "d") "goto-definition"
  keys text (normal select)
    ("[" "d") "goto-prev-diagnostic"
    ("]" "d") "goto-next-diagnostic"
    ("[" "D") "goto-first-diagnostic"
    ("]" "D") "goto-last-diagnostic"
    ("m" "i") "textobject-inside"
    ("m" "a") "textobject-around"
    ("m" "m") "match-brackets"
    ("m" "s") "surround-add"
    ("m" "r") "surround-replace"
    ("m" "d") "surround-delete"
    "C-c" "toggle-comments"
    ("space" "c") "toggle-comments"
    ("space" "C") "toggle-block-comments"
    ("space" "A-c") "toggle-line-comments"
    "Esc" "escape"
  keys text insert
    "Esc" "escape"
    "Left" "move-left"
    "Right" "move-right"
    "Up" "move-up"
    "Down" "move-down"
    "Backspace" "delete-backward"
    "Delete" "delete-forward"
    "Enter" "insert-newline"
    "Tab" "insert-tab"
  keys data (normal select)
    "?" "help"
  keys filter-list (normal select)
    "/" "data.filter"
  keys data (normal select)
    "v" "data.select-mode"
    "Esc" "data.escape"
    "C" "data.copy-selection-down"
    "," "data.keep-primary"
    "%" "data.select-all"
    "j" "data.move-down"
    "Down" "data.move-down"
    "k" "data.move-up"
    "Up" "data.move-up"
    ("g" "w") "data.goto-word"
    ("g" "g") "data.goto-first"
    ("g" "e") "data.goto-last"
    "C-d" "data.page-half-down"
    "C-u" "data.page-half-up"
    "x" "data.extend-lines"
    "R" "data.refresh"
  keys git-sidebar (normal select)
    "Enter" "git.sidebar.open"
  keys stack-manager (normal select)
    "\"" "data.select-register"
    "y" "yank"
    "p" "paste-after"
    "P" "paste-before"
    "u" "undo"
    "A-d" "delete-without-yank"
  keys stack-manager normal
    ("d" "d") "delete"
    ("d" "a") (list "delete" "before-selection")
    ("d" "b") (list "delete" "after-selection")
  keys stack-manager select
    "d" "delete"
  keys stack-manager (normal select)
    ("m" "h") "stack.move-left"
    ("m" "j") "stack.move-down"
    ("m" "k") "stack.move-up"
    ("m" "l") "stack.move-right"
    ("s" "h") "stack.split-left"
    ("s" "j") "stack.split-down"
    ("s" "k") "stack.split-up"
    ("s" "l") "stack.split-right"
  keys session-manager (normal select)
    "Enter" "session.manager.attach"
    "n" "session.manager.create"
    "f" "data.refresh"
    "s" "session.manager.stop"
    "r" "session.manager.restart"
    "Home" "data.goto-first"
    "End" "data.goto-last"
  keys diff-formatted (normal select)
    ("space" "t") "diff.toggle-text"
  keys diff-text (normal select)
    ("g" "space") "diff.edit-source"
  keys preview-source (normal select)
    ("g" "f") "preview.open-source"
  keys preview-rows (normal select)
    "h" "preview.move-left"
    "j" "preview.move-down"
    "k" "preview.move-up"
    "l" "preview.move-right"
  keys global prompt
    "Enter" "prompt.submit"
    "Esc" "prompt.cancel"
    "Backspace" "prompt.delete-backward"
    "C-u" "prompt.clear"
    "Tab" "prompt.complete-next"
    "Down" "prompt.complete-down"
    "S-Tab" "prompt.complete-previous"
    "Up" "prompt.complete-up"
    "Left" "prompt.complete-left"
    "Right" "prompt.complete-right"
    "Home" "prompt.move-home"
    "End" "prompt.move-end"
    "Delete" "prompt.delete-forward"
    "A-g" "prompt.toggle-glob"
    "A-r" "prompt.toggle-regex"
  keys help (normal select)
    "q" "help.close"
    "Esc" "help.close"
    "p" "help.pin"
  keys minibuffer prompt
    "Enter" "prompt.submit"
    "Esc" "prompt.cancel"
    "Backspace" "prompt.delete-backward"
    "Delete" "prompt.delete-forward"
    "C-u" "prompt.clear"
    "Left" "prompt.move-left"
    "Right" "prompt.move-right"
    "Home" "prompt.move-home"
    "End" "prompt.move-end"
%register-builtin-statusline "default" default-statusline
configure
  stack-manager
    placement "current"
  git
    sidebar-side "left"
    split-direction "right"
  help
    statusline ""
    gutter #f
    header-style "ui.heading"

define : preview-statusline context
  statusline
    if (get context 'mode #f)
      array (status-mode-span context) : status-loading context
      . ""
    status-plugin context
    if (get context 'position #f) (status-text context) ""
%register-builtin-statusline "preview" preview-statusline
configure
  preview
    statusline "preview"
    gutter-left-padding 0
  directory
    statusline ""

define : diff-statusline context
  statusline
    array (status-mode-span context) : status-loading context
    status-plugin context
    status-source-position context
%register-builtin-statusline "diff" diff-statusline
configure
  diff
    statusline "diff"
    gutter-left-padding 0
