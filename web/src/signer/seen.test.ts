import { describe, expect, it } from 'vitest';
import { SEEN_MIN_MS, SeenTracker, visibilityCheckSupported } from './seen';

describe('signer: what has been shown before Approve', () => {
  it('the buttons alone are not enough: every part must have been fully visible for a moment', () => {
    const s = new SeenTracker(['title', 'line-0', 'order-0']);
    s.buttons(true, 0);
    expect(s.ready(5_000)).toBe(false); // a page clipped the frame down to its buttons
    expect(s.missing(5_000)).toEqual(['title', 'line-0', 'order-0']);
    for (const p of ['title', 'line-0', 'order-0']) s.part(p, true, 5_000);
    expect(s.ready(5_000 + SEEN_MIN_MS - 1)).toBe(false);
    expect(s.ready(5_000 + SEEN_MIN_MS)).toBe(true);
  });

  it('a flash shorter than the minimum does not count; a part seen long enough stays seen after it scrolls away', () => {
    const s = new SeenTracker(['a', 'b']);
    s.part('a', true, 0);
    s.part('a', false, SEEN_MIN_MS - 1); // flashed
    s.part('b', true, 0);
    s.part('b', false, SEEN_MIN_MS); // read, then scrolled out
    s.buttons(true, 1_000);
    expect(s.missing(2_000)).toEqual(['a']);
    expect(s.ready(2_000)).toBe(false);
    s.part('a', true, 2_000);
    expect(s.ready(2_000 + SEEN_MIN_MS)).toBe(true);
  });

  it('the buttons must be visible now', () => {
    const s = new SeenTracker(['a']);
    s.part('a', true, 0);
    s.buttons(true, 0);
    expect(s.ready(SEEN_MIN_MS)).toBe(true);
    s.buttons(false, SEEN_MIN_MS + 1); // clipped or covered again
    expect(s.ready(SEEN_MIN_MS + 2)).toBe(false);
    s.buttons(true, 2_000);
    expect(s.ready(2_000)).toBe(false); // not at once
    expect(s.ready(2_000 + SEEN_MIN_MS)).toBe(true);
  });

  it('ignores parts it does not know', () => {
    const s = new SeenTracker([]);
    s.part('x', true, 0);
    s.buttons(true, 0);
    expect(s.ready(SEEN_MIN_MS)).toBe(true);
  });
});

describe('visibilityCheckSupported', () => {
  it('needs IntersectionObserver v2 (isVisible on the entry)', () => {
    class Entry {}
    class EntryV2 {}
    Object.defineProperty(EntryV2.prototype, 'isVisible', { value: false });
    const v2 = { IntersectionObserver: class {}, IntersectionObserverEntry: EntryV2 };
    expect(visibilityCheckSupported(v2)).toBe(true);
    expect(visibilityCheckSupported({ IntersectionObserver: class {}, IntersectionObserverEntry: Entry })).toBe(false);
    expect(visibilityCheckSupported({})).toBe(false);
  });
});

describe('signer: the rows of an opened Details element', () => {
  it('while required they must have been seen like any part; released, they no longer hold Approve', () => {
    const s = new SeenTracker(['toggle']);
    s.part('toggle', true, 0);
    s.buttons(true, 0);
    expect(s.ready(SEEN_MIN_MS)).toBe(true);
    // Details opened: its rows are required
    s.require(['row-0', 'row-1']);
    expect(s.ready(SEEN_MIN_MS)).toBe(false);
    expect(s.missing(SEEN_MIN_MS)).toEqual(['row-0', 'row-1']);
    s.part('row-0', true, 1_000);
    s.part('row-1', true, 1_000);
    expect(s.ready(1_000 + SEEN_MIN_MS - 1)).toBe(false);
    expect(s.ready(1_000 + SEEN_MIN_MS)).toBe(true);
    // closed again: not required
    s.release(['row-0', 'row-1'], 2_000);
    expect(s.missing(2_000)).toEqual([]);
    // opened again: rows seen before stay seen
    s.require(['row-0', 'row-1']);
    expect(s.ready(2_000)).toBe(true);
  });

  it('an opened Details whose rows a page covers keeps Approve disabled', () => {
    const s = new SeenTracker(['toggle']);
    s.part('toggle', true, 0);
    s.buttons(true, 0);
    s.require(['row-0']);
    // the row is covered: the observer never reports it fully visible
    s.part('row-0', false, 100);
    expect(s.ready(10_000)).toBe(false);
    expect(s.missing(10_000)).toEqual(['row-0']);
  });
});
