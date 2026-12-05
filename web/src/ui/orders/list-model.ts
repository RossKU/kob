// What the orders list shows, and in which order. A position, an entry with its exits, is one card.
// Every other order is a row. A direct fill from the book (kob/takes.ts) is a row of history. The
// tabs are active and history. It is pure and built from the merged
// entries (orders-model.ts) and the grouped positions (kob/positions.ts).
import type { Position } from '../../kob/positions';
import type { TakeEntry } from '../../kob/takes';
import type { Hex } from '../../kob/types';
import type { OrderEntry, OrderRowModel } from './orders-model';

export type ListItem =
  | { type: 'single'; id: Hex }
  | { type: 'position'; id: Hex; position: Position; /** entry first, then exits; only members the wallet's entries know */ memberIds: Hex[] }
  | { type: 'take'; /** its txid */ id: Hex; take: TakeEntry };

export type ListTab = 'active' | 'history' | 'all';

/**
 * Entries are newest first. The first encountered member of a multi-order position emits the card
 * for the whole position. Single-order positions and orders without a position, such as records the
 * indexer does not know, are plain rows.
 */
export function buildListItems(entries: readonly OrderEntry[], positions: readonly Position[]): ListItem[] {
  const known = new Set(entries.map((e) => e.id));
  const positionOf = new Map<Hex, Position>();
  for (const p of positions) {
    if (p.kind === 'single') continue;
    for (const id of [p.entry?.covenant_id, ...p.exits.map((x) => x.covenant_id)]) if (id) positionOf.set(id, p);
  }
  const out: ListItem[] = [];
  const emitted = new Set<Hex>();
  for (const e of entries) {
    const p = positionOf.get(e.id);
    if (!p) {
      out.push({ type: 'single', id: e.id });
      continue;
    }
    if (emitted.has(p.id)) continue;
    emitted.add(p.id);
    const ids = [p.entry?.covenant_id, ...p.exits.map((x) => x.covenant_id)].filter((x): x is Hex => !!x && known.has(x));
    out.push({ type: 'position', id: p.id, position: p, memberIds: ids });
  }
  return out;
}

/** The orders of an item. A direct fill has none of the wallet's. */
export const itemMemberIds = (item: ListItem): Hex[] => (item.type === 'single' ? [item.id] : item.type === 'position' ? item.memberIds : []);

/**
 * The wallet's direct fill attempts as items, after the orders' items, merged newest first by time
 * (an order's placement, a take's send). `timeOf` is an order item's time in unix seconds.
 */
export function withTakeItems(items: readonly ListItem[], takes: readonly TakeEntry[], timeOf: (item: ListItem) => bigint | null): ListItem[] {
  if (!takes.length) return [...items];
  // The orders keep their order. Each take goes before the first order placed before it (the takes
  // are newest first), and the rest after the last order.
  const left = takes.map((take): ListItem & { type: 'take' } => ({ type: 'take', id: take.txid, take }));
  const at = (i: ListItem & { type: 'take' }): bigint => (i.take.atUnix !== null ? BigInt(i.take.atUnix) : 0n);
  const out: ListItem[] = [];
  let k = 0;
  for (const item of items) {
    const when = timeOf(item);
    if (when !== null) while (k < left.length && at(left[k]!) > when) out.push(left[k++]!);
    out.push(item);
  }
  while (k < left.length) out.push(left[k++]!);
  return out;
}

/**
 * An item is active while any member can still act (live), or when a member's fate is not known and
 * it needs the user's attention.
 */
export function itemIsActive(item: ListItem, rows: ReadonlyMap<Hex, OrderRowModel>): boolean {
  if (item.type === 'take') return false;
  return itemMemberIds(item).some((id) => {
    const r = rows.get(id);
    return !!r && (r.live || r.status === 'unknown');
  });
}

export function filterItems(items: readonly ListItem[], rows: ReadonlyMap<Hex, OrderRowModel>, tab: ListTab): ListItem[] {
  if (tab === 'all') return [...items];
  return items.filter((i) => itemIsActive(i, rows) === (tab === 'active'));
}

export function tabCounts(items: readonly ListItem[], rows: ReadonlyMap<Hex, OrderRowModel>): { active: number; history: number; all: number } {
  const active = items.filter((i) => itemIsActive(i, rows)).length;
  return { active, history: items.length - active, all: items.length };
}

/**
 * Live, cancellable orders of a token, or of all tokens when `token` is null. This is what "cancel
 * all" acts on.
 */
export function cancellableIds(rows: readonly OrderRowModel[], token: Hex | null): Hex[] {
  return rows.filter((r) => r.canCancel && (token === null || r.token === token)).map((r) => r.id);
}
