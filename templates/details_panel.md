{{#if collections}}
**Collections**
{{#each collections}}
- {{this}}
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
