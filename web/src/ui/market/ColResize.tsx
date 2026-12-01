// The drag handles between the columns of the trading row (book | chart | ticket), with three
// columns and a fine pointer. Each is a vertical separator that sets the width of the column at
// its outer side: the book's (`--mkt-book-w`) or the ticket's (`--mkt-ticket-w`), on the grid.
// The chart has the rest. A column is never narrower than its floor, and the chart keeps a least
// width, so a column cannot be dragged over it.
//
// Keys and pointer:
// - Drag, or ArrowLeft and ArrowRight in 16 px steps.
// - Home and End go to the ends.
// - Double-click or Enter resets to the default.
// The choice is kept in this browser. It is clamped again on load and whenever the window
// changes. Live data never moves it, because nothing here reads the book or the ticket's content.
import { useEffect, useLayoutEffect, useRef, useState } from 'preact/hooks';
import { t } from '../../i18n';

type Side = 'book' | 'ticket';

const STEP = 16;
/** The least width the chart keeps, in px. */
const CHART_MIN = 420;
const SPEC: Record<Side, { key: string; prop: string; area: string; other: string; min: number; max: number }> = {
  book: { key: 'kob.market.bookW', prop: '--mkt-book-w', area: '.mkt-area-book', other: '.mkt-area-ticket', min: 300, max: 640 },
  ticket: { key: 'kob.market.ticketW', prop: '--mkt-ticket-w', area: '.mkt-area-ticket', other: '.mkt-area-book', min: 320, max: 640 },
};

function stored(key: string): number | null {
  try {
    const v = Number(localStorage.getItem(key));
    return Number.isFinite(v) && v > 0 ? v : null;
  } catch {
    return null;
  }
}
function store(key: string, v: number | null): void {
  try {
    if (v === null) localStorage.removeItem(key);
    else localStorage.setItem(key, String(Math.round(v)));
  } catch {
    /* No storage. */
  }
}

const widthOf = (grid: HTMLElement, sel: string): number => grid.querySelector<HTMLElement>(sel)?.getBoundingClientRect().width ?? 0;

/** The column's least and most width, in px, for this grid: the most leaves the chart its least width. */
function bounds(grid: HTMLElement, side: Side): { min: number; max: number } {
  const s = SPEC[side];
  const gap = parseFloat(getComputedStyle(grid).columnGap) || 0;
  const room = Math.floor(grid.clientWidth - widthOf(grid, s.other) - 2 * gap - CHART_MIN);
  return { min: s.min, max: Math.max(s.min, Math.min(s.max, room)) };
}

/**
 * `grid` returns the `.mkt-grid` element. It renders one handle, a grid item placed over the gap
 * between the column of `side` and the chart.
 */
export function ColResize(props: { grid: () => HTMLElement | null; side: Side }) {
  const s = SPEC[props.side];
  const [chosen, setChosen] = useState<number | null>(() => stored(s.key));
  const [range, setRange] = useState<{ min: number; max: number; now: number }>({ min: 0, max: 0, now: 0 });
  const dragging = useRef<{ x: number; w: number } | null>(null);
  const latest = useRef<number | null>(chosen);
  latest.current = chosen;

  /**
   * Clamps the choice to the bounds of now, applies it to the grid, and publishes the numbers the
   * handle's aria values read.
   */
  const sync = () => {
    const grid = props.grid();
    if (!grid) return;
    const { min, max } = bounds(grid, props.side);
    const c = latest.current;
    const v = c === null ? null : Math.min(max, Math.max(min, c));
    if (v === null) grid.style.removeProperty(s.prop);
    else grid.style.setProperty(s.prop, `${v}px`);
    setRange((o) => {
      const now = Math.round(v ?? widthOf(grid, s.area));
      return o.min === min && o.max === max && o.now === now ? o : { min, max, now };
    });
  };
  useLayoutEffect(sync, [chosen]);
  useEffect(() => {
    const grid = props.grid();
    if (!grid) return;
    window.addEventListener('resize', sync);
    // The other column's width is this one's bound: it is read again when the grid's style changes.
    const mo = new MutationObserver(sync);
    mo.observe(grid, { attributes: true, attributeFilter: ['style'] });
    sync();
    return () => {
      window.removeEventListener('resize', sync);
      mo.disconnect();
      grid.style.removeProperty(s.prop);
    };
  }, []);
  useEffect(() => () => document.body.classList.remove('mkt-col-resizing'), []);

  const set = (v: number | null, keep = true) => {
    latest.current = v;
    setChosen(v);
    if (keep) store(s.key, v);
  };
  const clamp = (v: number) => Math.min(range.max, Math.max(range.min, v));
  /** The book grows to the right, the ticket to the left. */
  const dir = props.side === 'book' ? 1 : -1;

  const onDown = (e: PointerEvent) => {
    if (e.button !== 0) return;
    dragging.current = { x: e.clientX, w: range.now };
    (e.currentTarget as HTMLElement).setPointerCapture(e.pointerId);
    document.body.classList.add('mkt-col-resizing');
    e.preventDefault();
  };
  const onMove = (e: PointerEvent) => {
    const d = dragging.current;
    if (d) set(clamp(d.w + dir * (e.clientX - d.x)), false);
  };
  const onUp = (e: PointerEvent) => {
    if (!dragging.current) return;
    dragging.current = null;
    document.body.classList.remove('mkt-col-resizing');
    store(s.key, latest.current);
    try {
      (e.currentTarget as HTMLElement).releasePointerCapture(e.pointerId);
    } catch {
      /* Already released. */
    }
  };
  const onKey = (e: KeyboardEvent) => {
    let next: number | null | undefined;
    if (e.key === 'ArrowLeft') next = clamp(range.now - dir * STEP);
    else if (e.key === 'ArrowRight') next = clamp(range.now + dir * STEP);
    else if (e.key === 'Home') next = range.min;
    else if (e.key === 'End') next = range.max;
    else if (e.key === 'Enter') next = null;
    if (next === undefined) return;
    e.preventDefault();
    set(next);
  };

  return (
    <div
      class={`mkt-col-resize mkt-col-resize-${props.side}`}
      role="separator"
      aria-orientation="vertical"
      aria-label={t(`market.resize.${props.side}.label`)}
      aria-valuemin={range.min}
      aria-valuemax={range.max}
      aria-valuenow={range.now}
      tabIndex={0}
      title={t(`market.resize.${props.side}.hint`)}
      data-testid={`market-col-resize-${props.side}`}
      onPointerDown={onDown}
      onPointerMove={onMove}
      onPointerUp={onUp}
      onPointerCancel={onUp}
      onDblClick={() => set(null)}
      onKeyDown={onKey}
    >
      <i aria-hidden="true" />
    </div>
  );
}
