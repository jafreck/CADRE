import type { ZodType } from 'zod';
/**
 * Extract and JSON-parse the first fenced block with the given marker from content.
 * Defaults to ```cadre-json``` when no marker is specified.
 * Returns the parsed value, or null if no such block exists or the JSON is invalid.
 *
 * When a Zod `schema` is provided the parsed value is validated against it and
 * the return type narrows to `T | null`.  A `ZodError` is thrown when the block
 * exists but fails validation.
 *
 * The closing fence must appear at the start of a line (preceded by a real newline).
 * This prevents false matches against ``` sequences embedded inside JSON string values
 * as escape sequences (e.g. `\n```ts` stored as two chars `\n` + backtick-backtick-backtick).
 */
export interface ExtractCadreJsonOptions {
    /** Which matching fenced block to extract when multiple blocks exist. Defaults to `'first'`. */
    select?: 'first' | 'last';
}
export declare function extractCadreJson<T>(content: string, schema: ZodType<T>, marker?: string, options?: ExtractCadreJsonOptions): T | null;
export declare function extractCadreJson(content: string, schema?: undefined, marker?: string, options?: ExtractCadreJsonOptions): unknown | null;
/**
 * Like extractCadreJson, but also returns the underlying parse error message when
 * both the initial JSON.parse and the recovery attempt fail.
 *
 * Returns `{ parsed: value, parseError: null }` on success, or
 * `{ parsed: null, parseError: "…message…" }` on failure.
 */
export declare function extractCadreJsonWithError(content: string, marker?: string, options?: ExtractCadreJsonOptions): {
    parsed: unknown | null;
    parseError: string | null;
};
//# sourceMappingURL=cadre-json.d.ts.map