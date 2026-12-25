// The private-key frame signs only a closed list of transaction shapes (findings R9FB-1, R9FB2-1, R9FB2-2).
//
// The frame has no node facts and no planner claims, so a general decoder cannot be made sound
// against a hostile app by adding conditions to it. Each shape here names exactly which inputs may
// be present (by what the wallet's signature binds), which outputs, and what each output must be. A
// transaction that matches no shape, or one shape plus anything extra, is refused with one sentence.
//
// What a shape may rest on: every output in full (value, script, covenant
// binding); every outpoint; the payload; the wallet-signed inputs' scripts and amounts, so their plan
// states (the decoder checks each script against its plan); a genesis id recomputed from an outpoint
// and its outputs (kob/covenant-id.ts). Never `roles`, `expected`, a hint, or a claimed covenant id.
// Of an unsigned input only its presence and outpoint count: not its script, not its KAS amount.
// What an unsigned input really holds beyond what an output takes is fee, and the fee on screen is
// the claimed inputs less the outputs, so an unsigned input is admitted only where the frame can
// tell from bound data that the UTXO at that outpoint carries no KAS a covenant leaves unpinned.
//
// The shapes:
// - send: the wallet's own coins and tokens to its own key and to other keys (each on its own line).
// - place: send plus orders this transaction creates (placement records re-derived as genesis) and
//   their custodies; payments to other keys are lines.
// - take: fills of other makers' orders, nothing of the wallet's orders, no new order. The payout
//   to each maker is no line (the wallet's KAS and token rows carry it); the average price is from
//   the wallet's bound net.
// - end (cancel one, cancel-all groups, refund, a cancel-replace's cancel half, a claim that ends):
//   orders of the wallet the wallet signs, none continuing; no payment to another key; what each
//   held comes back (the decoder's output-side rule), plus new orders for a replace.
// - continue (amend in place, sweep, a claim that continues): orders of the wallet that continue as
//   one output each under their TRUE covenant id; no payment to another key; no order ends; no new
//   order. A token output owned by a covenant is the continuing order's custody.
//
// What the frame refuses ("this action needs a wallet extension"):
// - a fill next to an own order or a placement;
// - an order ending next to one continuing;
// - a transaction with a signed input that is not a coin, token or order of the wallet's key;
// - an unsigned KRON token input that is not the wallet's own holding, next to a signed coin of the
//   wallet's key (`kronByPresence`);
// - a creator lock's coin in any transaction but its unlock (`lockOutsideUnlock`);
// - an unsigned input outside the closed list of `unsignedNotAdmitted`.
import { isGenesisBinding } from '../kob/covenant-id';
import { boughtOf, fillArg, type DecodedInput, type DecodedOutput, type SigningSummary } from '../kob/decode';
import { creatorLock } from '../kob/creator-lock';
import { custodiesOf, extensionOf, familyOfKind, pairFactsOf } from '../kob/order-facts';
import { ignoresGuard } from '../kob/retired';
import { KCC20_SCHEME_P2SH, KRON_ID_ADDR, acceptsAsSellCustody, programOfHash } from '../kob/token-state';
import type { BuiltTx, Hex, OrderState, SigPlan } from '../kob/types';
import type { KobWasm } from '../kob/wasm';
import { formatKas } from '../kob/units';
import { t } from '../i18n';

export type FrameShape = 'send' | 'place' | 'take' | 'end' | 'continue';

/** A line of a shape. `id` names what it says, for the frame's tier (summary.ts `DETAIL_LINE_IDS`). */
export interface ShapeLine { id: string; label: string; value: string; dir: 'in' | 'out' | null; mono?: boolean }
export type ShapeVerdict = { ok: true; shape: FrameShape; lines: ShapeLine[] } | { ok: false; reason: string };

const refuse = (reason: string): ShapeVerdict => ({ ok: false, reason });

/**
 * Who an output pays: the recipient's whole public key (never shortened in the middle: a key with a
 * chosen head and tail is cheap to grind), said to be a public key. The frame does not encode an
 * address, because the network prefix would be the app's word. A script it cannot read is said so.
 */
const recipientOf = (o: DecodedOutput): string => (o.recipient ? t('signer.shape.publicKey', { key: o.recipient }) : t('signer.net.unknownScript'));

/**
 * The first unsigned KRON token input that is not the wallet's own holding, in a transaction that
 * also spends a signed coin of the wallet's key (a P2PK coin or a creator lock coin), or null.
 *
 * A KRON program whose holders are authorised by address presence (holder type 3) lets any P2PK
 * input of the owner authorise every type 3 unit of that owner, with no signature of its own. Of an
 * unsigned input the wallet's signature binds only the outpoint. So next to a signed coin of the
 * key, an input the app calls a custody or another's unit may be the wallet's own unit on chain,
 * and the frame would count it as received or released. An input the app calls the wallet's own
 * holding is counted as spent by the wallet. Against an order that ends that is the worst case for
 * the wallet; against an order that continues the decoder counts only the holdings the wallet
 * signs (kob/decode.ts `outputSideHoldings`), and `unsignedNotAdmitted` bounds which such
 * holdings may be unsigned.
 */
export function kronByPresence(s: SigningSummary, built: BuiltTx, maker: Hex): DecodedInput | null {
  if (!s.inputs.some((d) => d.willSign && d.type === 'kas' && d.ownedBy === 'maker')) return null;
  return s.inputs.find((d) => {
    const plan = built.plans[d.index] as { kind?: string } | undefined;
    if (d.willSign || plan?.kind !== 'kronToken') return false;
    return !(d.type === 'token' && d.ownedBy === 'maker' && d.token?.owner === maker && d.token.ownerScheme === KRON_ID_ADDR);
  }) ?? null;
}

/**
 * The input that keeps a transaction spending a creator lock's coin from being that lock's unlock
 * and nothing else, or null. Null also when no input is a lock's coin.
 *
 * The KCC-20 programs authorise a token UTXO of owner scheme 0x03 when the transaction spends an
 * input at `P2SH(owner)`, with no signature of the token input's own. A manual lock's script checks
 * only the time and the key's signature. So once the lock is open, the signed coin authorises the
 * lock's tokens in any transaction. Of an unsigned input the wallet's signature binds only the
 * outpoint, so next to the coin an input the app calls an ask's or an order's custody may be the
 * locked share on chain.
 *
 * An unlock spends one lock coin of the wallet's key, the token UTXOs that lock holds (claimed by
 * their states and naming the coin as their owner witness) and signed P2PK coins of the key. It
 * makes no order and fills none. An unsigned input claimed as the lock's tokens is counted as the
 * wallet's own, the worst case for the wallet. The coin's terms are bound: it is signed, and the
 * decoder checks its script against the lock of the plan's terms.
 */
export function lockOutsideUnlock(s: SigningSummary, built: BuiltTx, maker: Hex, kob: KobWasm): DecodedInput | null {
  const plans = built.plans as readonly SigPlan[];
  const coins = s.inputs.filter((d) => plans[d.index]?.kind === 'creatorLock');
  if (!coins.length) return null;
  const coin = coins[0]!;
  if (coins.length > 1) return coins[1]!;
  const plan = plans[coin.index] as Extract<SigPlan, { kind: 'creatorLock' }>;
  if (!coin.willSign || coin.type !== 'kas' || coin.ownedBy !== 'maker' || plan.key.toLowerCase() !== maker) return coin;
  let authority: Hex;
  try {
    authority = creatorLock(kob, { until: plan.until, key: plan.key }).authority.toLowerCase();
  } catch {
    return coin;
  }
  if (s.orders.length || s.take || s.outputs.some((o) => o.kind === 'order' || o.kind === 'custody' || o.kind === 'fill-payout' || o.kind === 'fill-continue')) return coin;
  const ownCoin = (d: DecodedInput) => d.willSign && plans[d.index]?.kind === 'p2pk' && d.type === 'kas' && d.ownedBy === 'maker';
  const lockToken = (d: DecodedInput) => {
    const p = plans[d.index];
    if (d.willSign || (p?.kind !== 'tokenLeader' && p?.kind !== 'tokenDelegator')) return false;
    if (p.witness.kind !== 'p2sh' || p.witness.value !== coin.index) return false;
    return d.type === 'token' && d.ownedBy === 'maker' && !!d.token?.locked && d.token.ownerScheme === KCC20_SCHEME_P2SH && d.token.owner.toLowerCase() === authority;
  };
  return s.inputs.find((d) => d !== coin && !ownCoin(d) && !lockToken(d)) ?? null;
}

/**
 * The first input the wallet does not sign that the frame does not admit, or null.
 *
 * On chain anyone may fill or refund a resting order without its maker's signature. The order's
 * input also authorises every UTXO the order owns, because KCC-20 owner scheme 0x04 asks only that
 * the order's input be in the transaction. Of an unsigned input the wallet's signature binds only
 * the outpoint: not its script and not its KAS amount. So the app's claim of what an unsigned input
 * is may hide the wallet's own resting order or its custody. A full fill of an ask pins the maker's
 * payout but not where the custody goes. A fill of a bid pins the delivery and the refund of the
 * remainder but not the price it pays for the tokens: that KAS is fee, and the fee on screen is
 * computed from the claimed amounts. The decoder counts the value of every unsigned
 * covenant-owned input as released, not as the wallet's. So every unsigned input must be one of:
 * - (a) in a take the decoder reads: an order the take fills, or a UTXO such an order owns;
 * - (b) a holding of an order input the wallet signs: one input for each custody and for the
 *   bought-custody its state names, of exactly the state its contract accepts there;
 * - (c) the wallet's own KRON unit of a program whose holders are authorised by address presence,
 *   next to a signed coin of the wallet's key, or a share of the wallet's creator lock in its
 *   unlock (`kronByPresence` and `lockOutsideUnlock` bound where those may be);
 * - (d) the wallet's own order in its refund, with the holdings of (b) of that order, next to
 *   inputs of (c) only.
 * A token input claimed with an amount of zero is never admitted: it carries no token, so a UTXO
 * with no token (an order, a coin) can stand at its outpoint without the token program noticing.
 *
 * A UTXO an order owns beyond its holdings (a stray, a foreign stray) is the app's word: any UTXO
 * of the wallet that needs no signature of the wallet can stand at its outpoint, its own resting
 * bid among them, whose price would leave as fee. So strays are not admitted, and a sweep of strays
 * needs a wallet extension. A holding of (b) is named by the signed order's state: the token, the
 * amount and the class. A UTXO at that outpoint that is not the holding must carry the same tokens,
 * or the token program refuses one of the two worlds.
 *
 * Every transaction that the web app builds for a private-key wallet meets one of these. A fill of
 * another key's curve, conditional, pair or if-done order is no take the decoder reads, and the
 * app builds none (kob/take.ts), so it is refused. A cancel of an order with strays is built
 * without them for a private-key wallet (ui/orders/actions.ts).
 *
 * An order of the wallet in (a) is no take: the decoder reads only other keys' plain KobAsk and
 * KobBid fills as takes. In (b) the shape that follows pays no other key, so whatever an input
 * claimed as the signed order's holding really is comes back to the wallet or into its new orders.
 * The coin of an automatic creator lock is not in (c): the decoder counts it as released, and its
 * release needs no signature. In (d) the claimed entry is a refund (a settle or fill entry with
 * n == 0), with no fill, placement or payment to another key. A refund pins the order's value to
 * its maker at output i, in another form than a fill pins there, so a claimed refund that is a
 * fill on chain fails there or in the frame's own engine run (signer/frame-own-fill.test.ts).
 */
export function unsignedNotAdmitted(s: SigningSummary, built: BuiltTx, kob: KobWasm, maker: Hex): DecodedInput | null {
  const plans = built.plans as readonly SigPlan[];
  const ownedByOneOf = (d: DecodedInput, ids: ReadonlySet<string>) => !!d.token?.escrowOf && ids.has(lowerHex(d.token.escrowOf));
  const fills = new Set(s.take?.fills.map((f) => f.input) ?? []);
  const taken = new Set((s.take?.fills ?? []).map((f) => lowerHex(f.covenantId)).filter((c) => !!c));
  const signedOrders = s.inputs.filter((d) => d.willSign && d.type === 'order' && !!d.order?.covenantId);
  const ownUnsigned = s.inputs.filter((d) => !d.willSign && d.type === 'order' && !!d.order?.makerIsWallet);
  let refund: DecodedInput | null = null;
  if (ownUnsigned.length) {
    const own = ownUnsigned[0]!;
    if (ownUnsigned.length > 1 || !isOwnRefund(own, built) || s.take || signedOrders.length || s.orders.length) return own;
    if (s.outputs.some((o) => o.kind === 'payment-out' || o.kind === 'token-out' || o.kind === 'fill-payout' || o.kind === 'fill-continue')) return own;
    refund = own;
  }
  // (b) and (d): each holding of each such order, matched by one unsigned input
  const held = new Set<number>();
  for (const h of refund ? [...signedOrders, refund] : signedOrders) {
    if (!h.order?.covenantId) continue;
    const cov = lowerHex(h.order.covenantId);
    for (const want of holdingsOf(h, plans, kob)) {
      const k = s.inputs.find((t) => !t.willSign && !held.has(t.index) && t.type === 'token' && lowerHex(t.token?.escrowOf) === cov && want(t, plans[t.index]));
      if (k) held.add(k.index);
    }
  }
  const coin = s.inputs.some((d) => d.willSign && d.type === 'kas' && d.ownedBy === 'maker' && plans[d.index]?.kind === 'p2pk');
  const presenceUnit = (d: DecodedInput) => {
    const p = plans[d.index];
    return coin && p?.kind === 'kronToken' && d.ownedBy === 'maker' && d.token?.owner === maker && d.token.ownerScheme === KRON_ID_ADDR;
  };
  // a share of the wallet's creator lock: the decoder marks it only next to that lock's coin
  const lockShare = (d: DecodedInput) => d.ownedBy === 'maker' && !!d.token?.locked;
  const walletOwn = (d: DecodedInput) => d.type === 'token' && (presenceUnit(d) || lockShare(d));
  const noTokens = (d: DecodedInput) => d.type === 'token' && !(d.token && d.token.amount > 0n);
  const admitted = (d: DecodedInput) => !noTokens(d) && (fills.has(d.index) || ownedByOneOf(d, taken) || held.has(d.index) || walletOwn(d) || d === refund);
  return s.inputs.find((d) => !d.willSign && !admitted(d)) ?? null;
}

const lowerHex = (h: Hex | null | undefined): string => h?.toLowerCase() ?? '';

/** Whether token input `t` (its plan `p`) is one holding of an order. */
type Holding = (t: DecodedInput, p: SigPlan | undefined) => boolean;

/**
 * The holdings that order input `h` names in its state: each custody of an amount above zero, of
 * exactly the state its contract accepts as that custody (kob/token-state.ts
 * `acceptsAsSellCustody`), and a mode-1 order's bought-custody (its token, template, class and
 * `bought`, owned by the order, no borrowing). A state that cannot be read names none.
 */
function holdingsOf(h: DecodedInput, plans: readonly SigPlan[], kob: KobWasm): Holding[] {
  const plan = plans[h.index];
  if (!plan || (plan.kind !== 'entry' && plan.kind !== 'retiredCancel')) return [];
  const cov = lowerHex(h.order!.covenantId);
  let st: OrderState;
  let held: { token: Hex; amount: bigint }[];
  try {
    st = kob.decodeState(plan.template, plan.state) as OrderState;
    held = custodiesOf(st, kob).filter((c) => c.amount > 0n);
  } catch {
    return [];
  }
  const pf = pairFactsOf(st);
  const anyGuard = plan.kind === 'retiredCancel' && ignoresGuard(kob, plan.retired);
  const stateOf = (p: SigPlan | undefined): unknown => (p as { state?: unknown } | undefined)?.state ?? null;
  const out: Holding[] = held.map((c) => {
    const facts = pf ? (c.token === pf.a.covId ? pf.a : c.token === pf.b.covId ? pf.b : null) : null;
    const family = facts ? (facts.family ?? 'kcc20') : familyOfKind(st.kind);
    const ext = family === 'kron' ? null : facts ? facts.ext : extensionOf(st);
    // an unbound curve names token 0: its custody is the output of the order's own transaction
    const zero = /^0+$/.test(c.token);
    return (t, p) => {
      if (zero ? lowerHex(t.outpoint.txid) !== lowerHex(h.outpoint.txid) : lowerHex(t.token?.ref.covenantId) !== lowerHex(c.token)) return false;
      return acceptsAsSellCustody(stateOf(p), { owner: cov, amount: c.amount, ext, anyGuard });
    };
  });
  const b = boughtOf(st);
  if (b) {
    out.push((t, p) => {
      if ((p?.kind !== 'tokenLeader' && p?.kind !== 'tokenDelegator') || p.template !== programOfHash(b.tplHash) || lowerHex(t.token?.ref.covenantId) !== lowerHex(b.token)) return false;
      return acceptsAsSellCustody(stateOf(p), { owner: cov, amount: b.amount, ext: b.ext, anyGuard: false });
    });
  }
  return out;
}

/**
 * Whether unsigned order input `d` is claimed as a refund: a refund or close entry, or a settle or
 * fill entry with n == 0.
 */
function isOwnRefund(d: DecodedInput, built: BuiltTx): boolean {
  const plan = built.plans[d.index];
  if (!d.order?.covenantId || d.order.action !== 'refund' || plan?.kind !== 'entry') return false;
  const entry = plan.entry.toLowerCase();
  if (entry === 'refund' || entry === 'close') return true;
  return (entry === 'settle' || entry === 'fill') && fillArg(plan.args[0]) === 0n;
}

/** Judges a decoded transaction's shape for the frame. */
/** A token amount as the screen names it: scaled with its stated source, else smallest units of the whole id. */
export type TokenFmt = (covenantId: Hex, amount: bigint) => string;
const rawFmt: TokenFmt = (covenantId, amount) => t('signer.shape.rawUnits', { amount: String(amount), token: covenantId });

/**
 * The average price of a take per whole token, in sompi: the wallet's KAS without the fee
 * (`kas`, in sompi) for `amount` base units of a token of `decimals`. A remainder rounds against
 * the wallet, up on a buy and down on a sale, so the price keeps 8 decimal places of KAS.
 */
export function averagePrice(kas: bigint, amount: bigint, decimals: number, buys: boolean): bigint {
  const n = kas * 10n ** BigInt(decimals);
  return buys ? (n + amount - 1n) / amount : n / amount;
}

/**
 * Judges a transaction against the frame's shapes. `decimalsOf` gives the decimals of a token the
 * frame has a hint for that does not come from an order's own scale, else null: a take of such a
 * token shows no average price.
 */
export function frameShape(s: SigningSummary, built: BuiltTx, maker: Hex, kob: KobWasm, fmt: TokenFmt = rawFmt, decimalsOf: (covenantId: Hex) => number | null = () => null): ShapeVerdict {
  const tx = built.tx;
  const signed = s.inputs.filter((d) => d.willSign);
  const unsigned = s.inputs.filter((d) => !d.willSign);
  const isCoin = (d: DecodedInput) => d.type === 'kas' && d.ownedBy === 'maker';
  const isOwnToken = (d: DecodedInput) => d.type === 'token' && d.ownedBy === 'maker' && !!d.token && (d.token.owner === maker || !!d.token.locked);
  const isOwnOrder = (d: DecodedInput) => d.type === 'order' && !!d.order?.makerIsWallet;
  const stray = signed.find((d) => !isCoin(d) && !isOwnToken(d) && !isOwnOrder(d));
  if (stray) return refuse(t('signer.shape.signedOther', { input: stray.index }));
  const presence = kronByPresence(s, built, maker);
  if (presence) return refuse(t('signer.shape.kronByPresence', { input: presence.index }));
  const lockStray = lockOutsideUnlock(s, built, maker, kob);
  if (lockStray) return refuse(t('signer.shape.lockOutsideUnlock', { input: lockStray.index }));
  const notAdmitted = unsignedNotAdmitted(s, built, kob, maker);
  if (notAdmitted) return refuse(t('signer.shape.unsignedInput', { input: notAdmitted.index }));
  const own = signed.filter(isOwnOrder);
  // an order input the wallet does not sign is a fill of a resting order, whoever its claimed maker
  const others = unsigned.filter((d) => d.type === 'order');
  const continues = (i: number) => tx.outputs.some((x) => x.covenant?.authorizingInput === i && !isGenesisBinding(kob, tx, i, x.covenant.covenantId));
  const continuing = own.filter((d) => continues(d.index));
  const ending = own.filter((d) => !continues(d.index));
  const created = s.orders.filter((o) => o.amendedFrom === undefined && o.sweptFrom === undefined && o.claimedFrom === undefined);
  const createdIds = new Set(created.map((o) => o.covenantId.toLowerCase()));
  const continuedIds = new Set<string>();
  for (const d of continuing) for (const x of tx.outputs) if (x.covenant?.authorizingInput === d.index && !isGenesisBinding(kob, tx, d.index, x.covenant.covenantId)) continuedIds.add(x.covenant.covenantId.toLowerCase());
  const kinds = new Set(s.outputs.map((o) => o.kind));
  const payments = s.outputs.filter((o) => o.kind === 'payment-out' || o.kind === 'token-out');
  const fillOuts = s.outputs.filter((o) => o.kind === 'fill-payout' || o.kind === 'fill-continue');
  if (kinds.has('unknown') || kinds.has('unknown-covenant')) return refuse(t('signer.shape.unknownOutput'));
  // a token output owned by a covenant is a custody of an order created here or of one that continues
  const custodyOf = (o: DecodedOutput) => o.token?.escrowOf?.toLowerCase() ?? null;
  const badCustody = s.outputs.find((o) => o.kind === 'custody' && !createdIds.has(custodyOf(o) ?? '') && !continuedIds.has(custodyOf(o) ?? ''));
  if (badCustody) return refuse(t('signer.shape.custodyElsewhere', { output: badCustody.index }));
  const lines: ShapeLine[] = [];
  // A payment of KAS to another key, named by its whole public key. The covenant's own payout to
  // the maker of a filled order is no line: it is checked above to pay that maker's key, and the
  // wallet's KAS and token rows carry what it costs.
  const paid = (os: readonly DecodedOutput[]) => {
    for (const o of os) if (!o.token && o.value > 0n) lines.push({ id: 'paid', label: t('signer.shape.paidRecipient'), value: t('signer.shape.toValue', { amount: `${formatKas(o.value)} KAS`, to: recipientOf(o) }), dir: 'out', mono: true });
  };

  if (others.length) {
    // take: fills of other makers' orders and nothing else of the wallet's
    if (own.length) return refuse(t('signer.shape.fillWithOwn'));
    if (created.length) return refuse(t('signer.shape.fillWithPlace'));
    // Each output of a take is classified from bound data before anything is called a payment:
    // - a true continuation of a filled order (its binding authorised by that order's input and not
    //   the genesis id of its outpoint) stays in that order: its own remainder, funded by its inputs;
    // - a token output owned by such a continuing order is its remaining custody;
    // - an output paying a filled order's maker (P2PK) is that order's payout, which the wallet's KAS
    //   and token rows and the average price carry;
    // - anything else under a fill is refused, never a line.
    const taken = new Set(others.map((d) => d.index));
    const continuingTaken = new Set<string>();
    for (const x of tx.outputs) {
      const c = x.covenant;
      if (c && taken.has(c.authorizingInput) && !isGenesisBinding(kob, tx, c.authorizingInput, c.covenantId)) continuingTaken.add(c.covenantId.toLowerCase());
    }
    let staysKas = 0n;
    const staysTokens = new Map<Hex, bigint>();
    for (const o of fillOuts.filter((x) => x.kind === 'fill-continue')) {
      const c = tx.outputs[o.index]?.covenant;
      const own = o.token ? continuingTaken.has(custodyOf(o) ?? '') : !!c && continuingTaken.has(c.covenantId.toLowerCase());
      if (!own) return refuse(t('signer.shape.unknownOutput'));
      if (o.token) staysTokens.set(o.token.ref.covenantId, (staysTokens.get(o.token.ref.covenantId) ?? 0n) + o.token.amount);
      else staysKas += o.value;
    }
    for (const o of fillOuts.filter((x) => x.kind === 'fill-payout')) if (!o.recipient) return refuse(t('signer.shape.unknownOutput'));
    paid(payments);
    // what moves between a filled order's inputs and its own continuation is not the wallet's: said
    // apart, with no direction
    if (staysKas > 0n) lines.push({ id: 'stays', label: t('signer.shape.stays'), value: `${formatKas(staysKas)} KAS`, dir: null });
    for (const [tok, v] of staysTokens) lines.push({ id: 'staysTokens', label: t('signer.shape.staysTokens'), value: fmt(tok, v), dir: null });
    // The fills' amount is the app's word (claimed arguments). It must be what the bound outputs
    // give the wallet. The average price is the wallet's bound KAS without the fee, per whole token
    // of the hinted decimals (`averagePrice`). Without such decimals there is no price row: an
    // order's own scale is its maker's choice.
    if (s.take) {
      const tok = s.net.tokens.find((x) => x.ref.covenantId === s.take!.ref.covenantId);
      const got = tok ? (tok.walletDelta < 0n ? -tok.walletDelta : tok.walletDelta) : 0n;
      if (got !== s.take.amount) return refuse(t('signer.shape.takeMismatch'));
      const buys = s.take.side === 'buy';
      const kas = buys ? -s.net.kas.walletDelta - s.net.kas.fee : s.net.kas.walletDelta + s.net.kas.fee;
      const decimals = decimalsOf(s.take.ref.covenantId);
      if (kas > 0n && got > 0n && decimals !== null) lines.push({ id: 'avgPrice', label: t('signer.shape.avgPrice'), value: `${formatKas(averagePrice(kas, got, decimals, buys))} KAS`, dir: null });
    }
    return { ok: true, shape: 'take', lines };
  }
  if (fillOuts.length) return refuse(t('signer.shape.fillWithoutOrder'));
  if (!own.length) {
    paid(payments);
    return { ok: true, shape: created.length ? 'place' : 'send', lines };
  }
  if (ending.length && continuing.length) return refuse(t('signer.shape.endAndContinue'));
  if (payments.length) return refuse(t('signer.shape.payWithOrder'));
  if (continuing.length) {
    // a claim may place what it claims (claim-place): the new orders' terms are shown in full
    const claims = continuing.every((d) => s.orders.some((o) => o.claimedFrom === d.index));
    if (created.length && !claims) return refuse(t('signer.shape.continueWithPlace'));
    // a continuing order keeps what its next state holds: a custody output under its true id of
    // exactly that amount, or (the custody untouched) nothing of that token reaching the wallet
    // beyond what is less than the custody (strays); the decoder's output-side rule checks the latter
    for (const d of continuing) {
      const next = s.orders.find((o) => o.amendedFrom === d.index || o.sweptFrom === d.index || o.claimedFrom === d.index);
      const id = tx.outputs.find((x) => x.covenant?.authorizingInput === d.index && !isGenesisBinding(kob, tx, d.index, x.covenant.covenantId))!.covenant!.covenantId.toLowerCase();
      if (!next) return refuse(t('signer.shape.unknownOutput'));
      let held: { token: Hex; amount: bigint }[] = [];
      try {
        held = custodiesOf(next.state as OrderState, kob).filter((c) => c.amount > 0n);
      } catch {
        return refuse(t('signer.shape.unknownOutput'));
      }
      for (const c of held) {
        const kept = s.outputs.filter((o) => o.kind === 'custody' && custodyOf(o) === id && o.token!.ref.covenantId.toLowerCase() === c.token.toLowerCase()).reduce((a, o) => a + o.token!.amount, 0n);
        if (kept > 0n && kept !== c.amount) return refuse(t('signer.shape.custodyShort', { id, token: c.token, amount: String(c.amount) }));
      }
    }
    return { ok: true, shape: 'continue', lines };
  }
  // an ending order's input authorises no output but a new order's genesis
  for (const d of ending) {
    const x = tx.outputs.find((o) => o.covenant?.authorizingInput === d.index && !createdIds.has(o.covenant.covenantId.toLowerCase()));
    if (x) return refuse(t('signer.shape.unknownOutput'));
  }
  return { ok: true, shape: 'end', lines };
}
