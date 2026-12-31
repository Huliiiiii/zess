configure
  language rust
    injection-regex "rs|(?i:rust)"
  language wisp
    scope "source.wisp"
    file-types : array "w" "wisp"
    shebangs : array "wisp"
    comment-token ";"
    block-comment-tokens : array (options (start "#|") (end "|#"))
    indent : options (tab-width 2) (unit "  ")
