require "zess/status"

provide configure options

define : option-fields entries
  let loop
    : rest entries
      result : hash
    if (null? rest)
      . result
      let*
        : entry : car rest
          name : car entry
          key
            cond
              : symbol? name
                . name
              : string? name
                string->symbol name
              else
                error "option names must be strings or symbols"
        loop (cdr rest) : hash-insert result key : cadr entry

define-syntax options
  syntax-rules ()
    : _ (key value) ...
      %option-record : list (list (configure %name key) value) ...

define : selector-values selector
  let
    : names (cond ((list? selector) selector)
                  ((vector? selector) (immutable-vector->list selector))
                  (else (list selector)))
    unless (pair? names)
      error "configuration selector cannot be empty"
    for-each
      lambda : name
        unless (or (symbol? name) (string? name))
          error "configuration targets require names"
      . names
    . names

define : configure-targets handler selectors fields
  let loop
    : arguments '()
      remaining : map selector-values selectors
    if (null? remaining)
      apply handler : reverse : cons fields arguments
      for-each
        lambda : name
          loop (cons name arguments) : cdr remaining
        car remaining

; Expand sections and their fields in the same pass, before Steel can expand
; a name such as help as a macro call.
define-syntax configure
  syntax-rules (%section %fields %binding %name unquote %target %editor %session %aliases %which-key
                %action %mode-labels %status-formats %theme %keys %statusline
                %language %language-server %grammar %use-grammars)
    : _ %name (unquote expression)
      . expression
    : _ %name (part ...)
      list (configure %name part) ...
    : _ %name name
      quote name
    : _ %fields
      error "configure requires settings"
    : _ %fields (key value) ...
      list (list (configure %name key) value) ...
    : _ %fields invalid ...
      error "each setting requires a key and one value"
    : _ %binding (keys command (option value) ...)
      list (list (configure %name keys) command) : list (list (configure %name option) value) ...
    : _ %binding invalid
      error "each binding requires keys, a command and optional settings"
    : _ %section (target)
      error "configure requires settings"
    ; Steel matches syntax literals against lexical bindings. Prefix the tag
    ; so a local variable named editor can still supply a value under editor.
    : _ %section (kind item ...)
      configure %target (datum->syntax % kind) kind item ...
    : _ %target %editor _ field ...
      %configure-editor : configure %fields field ...
    : _ %target %session _ field ...
      %configure-session : configure %fields field ...
    : _ %target %which-key _ field ...
      %configure-which-key : configure %fields field ...
    : _ %target %aliases _ field ...
      %configure-aliases : configure %fields field ...
    : _ %target %action _ name field ...
      configure-targets %configure-action (list (configure %name name)) : configure %fields field ...
    : _ %target %action _
      error "action requires a name and settings"
    : _ %target %mode-labels _ field ...
      %configure-mode-labels : option-fields : configure %fields field ...
    : _ %target %status-formats _ field ...
      %configure-status-formats : option-fields : configure %fields field ...
    : _ %target %theme _ name role field ...
      configure-targets %configure-theme (list (configure %name name) (configure %name role)) : configure %fields field ...
    : _ %target %theme _ name
      error "theme requires a name, a role and settings"
    : _ %target %keys _ scope mode
      error "keys requires bindings"
    : _ %target %keys _ scope mode field ...
      configure-targets %configure-keys (list (configure %name scope) (configure %name mode)) : list (configure %binding field) ...
    : _ %target %keys _ scope
      error "keys requires a scope, a mode and bindings"
    : _ %target %statusline _ kind field ...
      configure-targets %configure-statusline (list (configure %name kind)) : option-fields : configure %fields field ...
    ; The language loader reads these declarations without evaluating the module.
    : _ %target %language _ item ...
      . #t
    : _ %target %language-server _ item ...
      . #t
    : _ %target %grammar _ item ...
      . #t
    : _ %target %use-grammars _ item ...
      . #t
    : _ %target tag kind field ...
      configure-targets %configure-view-options (list (configure %name kind)) : configure %fields field ...
    : _ %section target
      error : string-append "invalid configuration target or fields " : to-string 'target
    : _
      error "configure requires a target"
    : _ section ...
      begin (configure %section section) ...
