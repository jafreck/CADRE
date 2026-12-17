export function extractCadreJson(content, schema, marker, options) {
    const { parsed } = extractCadreJsonWithError(content, marker, options);
    if (parsed === null)
        return null;
    if (schema)
        return schema.parse(parsed);
    return parsed;
}
/**
 * Like extractCadreJson, but also returns the underlying parse error message when
 * both the initial JSON.parse and the recovery attempt fail.
 *
 * Returns `{ parsed: value, parseError: null }` on success, or
 * `{ parsed: null, parseError: "…message…" }` on failure.
 */
export function extractCadreJsonWithError(content, marker = 'cadre-json', options) {
    const escaped = marker.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
    const select = options?.select ?? 'first';
    const re = new RegExp('```' + escaped + '[ \\t]*\\r?\\n([\\s\\S]*?)\\r?\\n```[ \\t]*(?=\\r?\\n|$)', select === 'last' ? 'g' : '');
    let matchedBody = null;
    if (select === 'last') {
        let m;
        while ((m = re.exec(content)) !== null) {
            matchedBody = m[1];
        }
    }
    else {
        const match = content.match(re);
        if (match)
            matchedBody = match[1];
    }
    if (matchedBody === null)
        return { parsed: null, parseError: `No ${marker} block found` };
    const raw = matchedBody.trim();
    try {
        return { parsed: JSON.parse(raw), parseError: null };
    }
    catch {
        // Best-effort recovery: fix unescaped double-quotes inside JSON string values.
        try {
            return { parsed: JSON.parse(recoverUnescapedQuotes(raw)), parseError: null };
        }
        catch (recoveryError) {
            return { parsed: null, parseError: recoveryError.message };
        }
    }
}
/**
 * Walk through `raw` character-by-character and escape any `"` that appear
 * inside a JSON string value but are not already escaped.
 *
 * Heuristic: a `"` ends the current string only when the next non-whitespace
 * character is a valid JSON structural character (`,`, `}`, `]`, `:`) or
 * end-of-input. Otherwise the `"` is treated as an unescaped inner quote and
 * replaced with `\"`.
 */
function recoverUnescapedQuotes(raw) {
    let result = '';
    let inString = false;
    let i = 0;
    while (i < raw.length) {
        const ch = raw[i];
        if (!inString) {
            result += ch;
            if (ch === '"')
                inString = true;
        }
        else {
            if (ch === '\\') {
                // Consume the escape sequence as-is.
                result += ch;
                i++;
                if (i < raw.length)
                    result += raw[i];
            }
            else if (ch === '"') {
                // Peek past whitespace to determine if this is the closing quote.
                let j = i + 1;
                while (j < raw.length && /[ \t\r\n]/.test(raw[j]))
                    j++;
                const next = j < raw.length ? raw[j] : '';
                if (next === '' || /[,}\]:]/.test(next)) {
                    // Closing quote — end the string.
                    result += ch;
                    inString = false;
                }
                else {
                    // Unescaped quote inside the string — escape it.
                    result += '\\"';
                }
            }
            else {
                result += ch;
            }
        }
        i++;
    }
    return result;
}
//# sourceMappingURL=cadre-json.js.map