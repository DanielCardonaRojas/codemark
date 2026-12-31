{{#if collections}}
**Collections**
{{#each collections}}
- {{escape_markdown this}}
{{/each}}

{{/if}}
{{#if annotations}}
{{#each annotations}}
{{#if notes}}
{{notes}}
{{/if}}

{{#if context}}
**Context**
{{context}}
{{/if}}

{{/each}}
{{/if}}
