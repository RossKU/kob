/**
 * The one reader of numbers a user types: amounts, prices in both orientations, tips, budgets,
 * percents and slippage of the order ticket and the order dialogs, and every number of the
 * create-token form. Every field calls it, so the same text gets the same answer everywhere.
 *
 * The rule: after the surrounding whitespace is trimmed, a number is ASCII digits with at most
 * one `.` as the decimal point, and at least one digit. Anything else is refused, never fixed up:
 *
 * | typed          | result                                                     |
 * |----------------|------------------------------------------------------------|
 * | `1.5`, ` 1.5 ` | 1.5                                                        |
 * | `.5`, `5.`     | 0.5, 5                                                     |
 * | `1,5`          | refused (`format`)                                         |
 * | `1,500`        | refused (`format`)                                         |
 * | `1.500,5`      | refused (`format`)                                         |
 * | `1 500`        | refused (`format`)                                         |
 * | `1e3`, `0x10`  | refused (`format`)                                         |
 * | `+1`           | refused (`format`)                                         |
 * | `-1`           | refused (`negative`)                                       |
 * | `１．５`         | refused (`format`): full-width digits are not ASCII digits  |
 * | empty          | `empty`                                                    |
 *
 * A comma is refused rather than read as a decimal point, because `1,500` means 1.5 in one
 * locale and 1500 in another, and nothing in the text says which. Refusing it costs a retype;
 * guessing could price an order a thousand times off. It is never dropped either (that read
 * `1,5` as 15).
 */

export type NumberTextError = 'empty' | 'negative' | 'format';

/** A typed decimal split into its digit runs: `whole` is never empty, `frac` may be. */
export type DecimalText = { ok: true; whole: string; frac: string } | { ok: false; error: NumberTextError };

/** A typed whole number: ASCII digits only. */
export type WholeText = { ok: true; digits: string } | { ok: false; error: NumberTextError };

const DECIMAL = /^([0-9]*)(?:\.([0-9]*))?$/;

/** Reads typed decimal text by the rule above. */
export function readDecimalText(text: string | null | undefined): DecimalText {
  const s = (text ?? '').trim();
  if (s === '') return { ok: false, error: 'empty' };
  if (s.startsWith('-')) return { ok: false, error: 'negative' };
  const m = DECIMAL.exec(s);
  if (!m || (m[1] === '' && (m[2] ?? '') === '')) return { ok: false, error: 'format' };
  return { ok: true, whole: m[1] || '0', frac: m[2] ?? '' };
}

/** Reads a typed whole number (counts, decimals, levels): the rule above without a decimal point. */
export function readWholeText(text: string | null | undefined): WholeText {
  const r = readDecimalText(text);
  if (!r.ok) return r;
  // "5." and ".5" are decimals; a whole number has no point at all.
  if ((text ?? '').includes('.')) return { ok: false, error: 'format' };
  return { ok: true, digits: r.whole };
}

/** A typed whole number of at most `maxDigits` digits as a JS number, else null. */
export function readSmallWhole(text: string | null | undefined, maxDigits: number): number | null {
  const r = readWholeText(text);
  return r.ok && r.digits.length <= maxDigits ? Number(r.digits) : null;
}
