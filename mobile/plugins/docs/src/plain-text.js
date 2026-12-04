// model.ts uses plainText only to build a write's preview tag. This page is
// read-only, so a minimal stand-in keeps the bundle small.
export const plainText = (markdown, { limit = 320 } = {}) =>
  String(markdown).replace(/[#>*_`~\[\]()!-]/g, " ").replace(/\s+/g, " ").trim().slice(0, limit);
