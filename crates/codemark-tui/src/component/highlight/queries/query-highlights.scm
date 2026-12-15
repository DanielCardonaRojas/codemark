; Highlights for tree-sitter query files (`tsq`), parsed with the
; `tree-sitter-tsquery` grammar (tree-sitter-grammars/tree-sitter-query).
;
; Adapted from that grammar's `queries/query/highlights.scm`, which targets
; Neovim. Differences:
; - When several patterns capture the same node, tree-sitter-highlight keeps
;   the LAST one and drops the earlier pattern's whole match. So general rules
;   come first, specific ones after, and no private `@_name` captures (see the
;   predicate arguments below).
; - `#lua-match?` (Neovim-only; plain tree-sitter never evaluates it, so such a
;   pattern matches unconditionally) is rewritten as `#match?`.
; - `@spell` / `@nospell` are dropped.
; - Node names are `@keyword`, field names `@attribute`, whole captures (sigil
;   included) `@variable.parameter` and predicates `@function.call`: the
;   combination that keeps those four apart under the most bundled TextMate
;   themes (upstream's `@variable` / `@type` are uncolored in many of them).

(comment) @comment

; Comment directives, after the general comment rule so they win.
((program
  .
  (comment)*
  .
  (comment) @keyword.import)
  (#match? @keyword.import "^;+ *inherits *:"))

((program
  .
  (comment)*
  .
  (comment) @keyword.directive)
  (#match? @keyword.directive "^;+ *extends *$"))

((comment) @keyword.directive
  (#match? @keyword.directive "^;+\\s*format-ignore\\s*$"))

(string) @string

(escape_sequence) @string.escape

(capture) @variable.parameter

(named_node
  name: (identifier) @keyword)

(missing_node
  name: (identifier) @keyword)

(field_definition
  name: (identifier) @attribute)

(negated_field
  "!" @operator
  (identifier) @attribute)

(quantifier) @operator

"." @operator

"_" @constant.builtin

"MISSING" @keyword

[
  "["
  "]"
  "("
  ")"
] @punctuation.bracket

[
  ":"
  "/"
] @punctuation.delimiter

(predicate
  name: (identifier) @function.call)

(predicate
  "#" @function.call)

(predicate_type) @function.call

(predicate
  "." @punctuation.special)

; Predicate arguments, after the predicate-name rule so they win. Upstream
; captures the name as the private `@_name`; here it is `@function.call`,
; because when a later pattern takes over a node tree-sitter-highlight drops
; the earlier pattern's whole match: a `@_name` would either blank the name or,
; overridden, take the argument captures down with it.
((parameters
  (identifier) @number)
  (#match? @number "^[-+]?[0-9]+(\\.[0-9]+)?$"))

((predicate
  name: (identifier) @function.call
  parameters: (parameters
    .
    (capture)?
    .
    (identifier) @property))
  (#eq? @function.call "set"))

((predicate
  name: (identifier) @function.call
  parameters: (parameters
    (string) @string.regexp))
  (#any-of? @function.call "match" "not-match" "vim-match" "not-vim-match" "lua-match" "not-lua-match"))

((predicate
  name: (identifier) @function.call
  parameters: (parameters
    (string) @string.regexp
    .
    (string) .))
  (#any-of? @function.call "gsub" "not-gsub"))
