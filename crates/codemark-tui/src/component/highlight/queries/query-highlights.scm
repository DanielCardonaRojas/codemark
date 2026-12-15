; Highlights for tree-sitter query files (`tsq`), parsed with the
; `tree-sitter-tsquery` grammar (tree-sitter-grammars/tree-sitter-query).
;
; Adapted from that grammar's `queries/query/highlights.scm`, which targets
; Neovim. Differences:
; - tree-sitter-highlight gives a node the capture of the FIRST pattern that
;   matches it (Neovim: the last), so specific patterns come before general ones.
; - `#lua-match?` (Neovim-only; plain tree-sitter never evaluates it, so such a
;   pattern matches unconditionally) is rewritten as `#match?`.
; - `@spell` / `@nospell` are dropped.
; - Node names are `@keyword`, field names `@attribute`, whole captures (sigil
;   included) `@variable.parameter` and predicates `@function.call`: the
;   combination that keeps those four apart under the most bundled TextMate
;   themes (upstream's `@variable` / `@type` are uncolored in many of them).

; Comment directives, before the general comment rule.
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

(comment) @comment

; Predicates. The name pattern comes first so the private `@_name` captures
; below never shadow it.
(predicate
  name: (identifier) @function.call)

(predicate
  "#" @function.call)

(predicate_type) @function.call

(predicate
  "." @punctuation.special)

((parameters
  (identifier) @number)
  (#match? @number "^[-+]?[0-9]+(.[0-9]+)?$"))

((predicate
  name: (identifier) @_name
  parameters: (parameters
    .
    (capture)?
    .
    (identifier) @property))
  (#eq? @_name "set"))

((predicate
  name: (identifier) @_name
  parameters: (parameters
    (string) @string.regexp))
  (#any-of? @_name "match" "not-match" "vim-match" "not-vim-match" "lua-match" "not-lua-match"))

((predicate
  name: (identifier) @_name
  parameters: (parameters
    (string) @string.regexp
    .
    (string) .))
  (#any-of? @_name "gsub" "not-gsub"))

(escape_sequence) @string.escape

(string) @string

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
