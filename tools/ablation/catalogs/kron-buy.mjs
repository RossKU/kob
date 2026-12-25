// KRON buy-side suite: contracts/orders/kron (KobCondBidKron, KobIfdAskKron), no lots.
//
// The edits target the contract text with amounts in base units, prices in sompi per whole token,
// quoteOf rounding and the merge argument -(k * 2^53 + m).
//
// The base-unit checks have their own mutations: minFill, the quoteOf floor / ceil choices,
// price >= tip and the update parent guard. The 0x08 first-byte merge checks are defence in depth
// and HELD. IA24a / IA24b are defence in depth too: they are two independent binds of the booked
// exit, and removing either alone must NOT flip anything.
//
// Every other require of KobCondBidKron / KobIfdAskKron has an AU-KCB-* / AU-KIA-* entry. It is a
// confirmed flip, or a held defence-in-depth entry with its combined removal. The cross-contract
// defence in depth is:
// - the exit's n > 0 and the entry's m > 0 (AU-KCB-5, AU-KIA-13, combined AU-KCB-5x);
// - the entry's merge scale > 0 and the exit's scale > 0 (AU-KIA-12, combined AU-KIA-12x);
// - the update's scale > 0 and the evidence KobAskKron's scale > 0 (AU-KCB-39, combined
//   AU-KCB-39x). It is judged at the evidence input, which refuses its own negative scale.
//
// Bid refund: the terminal non-re-arm fill of KobCondBidKron sends the KAS beyond deliveryCarrier
// back to the maker once it is REFUND_MIN (1 KAS) or more. The entries are BR-1 .. BR-9. BR-6 is
// AU-*-25 with its rem < REFUND_MIN scenario NBR08. The witnesses are NBR* of
// kron_v2_buy_bid_refund, and PBR* are its positive controls.
// - The bound rem >= REFUND_MIN has three entries: if (false) (BR-7), > (BR-8: rem = REFUND_MIN
//   may not stay on the delivery) and >= REFUND_MIN - 1 (BR-9).
// - The bound `if (r < tx.inputs.length)` of refundTo has no flip. A slot beyond the input count
//   is legal. Without the bound the out-of-range OpInputCovenantId fails the script, so only the
//   positive control PBR08 sees it, as a rejected positive and never as an accepted attack.
// - The re-arm path (rearm) sends the remainder back to the entry, which checks it. There is no
//   refund there.
//
// The `require(iv >= 0)` lines of the touch readers (a negative evidence interval, AUDIT-2026-10,
// section 12) are the generated `-ivpos` entries (TB, TV, TK), witnessed by the touch batteries' 04n2 / 04n3
// (interval -R / -10^12 on an evidence UTXO one DAA old). 04n1 (interval -1 on a UTXO R - 1 DAA old)
// is not listed: another input of its transaction refuses it too.
//
// Checks without a witness attack (not in the catalog):
// - KobCondBidKron.update `require(side == SIDE_ASK)`. touch() returns SIDE_ASK (tk >= 0) or
//   SIDE_BID (tk < 0) and nothing else. The branch is entered only with side != SIDE_BID, so the
//   check cannot fail.
// - Cancel `require(sb.length == 65)` (both contracts). `sb[64]` of a shorter signature fails on
//   its own, and a longer one is no Schnorr signature for checkSig.
// - `require(refundTip >= 0)` (KobCondBidKron.refund, KobIfdAskKron refund and close). Its only
//   use is `tx.outputs[self].value + refundTip >= ...`. A negative refundTip raises what the maker
//   must receive. It only tightens the keeper's payout, so no transaction is accepted when the
//   check is removed.
import { del, rep, rx, rxDel } from '../lib/edits.mjs';
import { touchMutations } from '../lib/touch.mjs';

export const suite = {
  name: 'kron-buy',
  family: 'KRON adapter (v3, buy-side contracts)',
  testBin: 'kob_kron_v2_buy_tests',
  srcDir: 'contracts/orders/kron',
  templateMarker: /^=== KRON template (\S+)/,
  expectedTemplates: 2,
};

const T_TRAIL = 'kron_v2_buy_trail_cap_attack';
const T_LIFE = 'kron_v2_buy_lifecycle';
const T_NEG = 'kron_v2_buy_negative';
const T_RPT = 'kron_v2_buy_repeat_ifd_attacks';
const T_DUST = 'kron_v2_buy_lifecycle_dust_custody';
// Batteries of the base-unit checks.
const T_MINFILL = 'kron_v2_buy_v3_min_fill';
const T_ROUND = 'kron_v2_buy_v3_rounding';
const T_TIP = 'kron_v2_buy_v3_tip';
const T_MERGE = 'kron_v2_buy_v3_merge_push';
// Touch trigger batteries, one test fn per trigger kind.
const T_BS = 'kron_v2_buy_touch_cond_settle';
const T_BA = 'kron_v2_buy_touch_cond_arm';
const T_BT = 'kron_v2_buy_touch_cond_trail';
const T_AF = 'kron_v2_buy_touch_ifd_fill';
const T_AA = 'kron_v2_buy_touch_ifd_arm';
// Witnesses of the checks no other scenario reaches.
const T_AU_CB = 'kron_v2_buy_audit_cond_bid';
// The terminal non-re-arm fill of KobCondBidKron returns the KAS beyond deliveryCarrier once it is
// REFUND_MIN or more.
const T_BR = 'kron_v2_buy_bid_refund';
const T_AU_IA = 'kron_v2_buy_audit_ifd_ask';

export const mutations = [
  // ---- KobCondBidKron
  {
    id: 'CB1',
    file: 'KobCondBidKron',
    test: T_LIFE,
    expect: ['NS10'],
    note: 'settle: noStrays(selfId) call',
    edits: [rxDel('entry settle(', /^\s*noStrays\(selfId\);\s*$/m)],
  },
  {
    id: 'CB1b',
    file: 'KobCondBidKron',
    test: T_NEG,
    expect: ['KB-P3b'],
    inputOnly: ['KB-P3b'], // the token program rejects the 5-token-input transaction on its own input; the order input is what flips
    note: 'noStrays: scan bound require(cnt <= MAX_TOK_IN) (the scan is unrolled over MAX_TOK_IN slots: a further input is not scanned)',
    edits: [rxDel('function noStrays', /^\s*require\(cnt <= MAX_TOK_IN\);\s*$/m)],
  },
  {
    id: 'CB2',
    file: 'KobCondBidKron',
    test: T_LIFE,
    expect: ['NS11'],
    note: 'refund: require(OpCovInputCount(tokenCovId) == 0)',
    edits: [rxDel('entry refund()', /^\s*require\(OpCovInputCount\(tokenCovId\) == 0\);.*$/m)],
  },
  {
    id: 'CB3',
    file: 'KobCondBidKron',
    run: { [T_LIFE]: ['NS12'], [T_BA]: ['NTV23'], [T_BT]: ['NTW23'] },
    note: 'update refuses token inputs owned by the order (touch: the evidence fill brings foreign token inputs)',
    edits: [rxDel('entry update(', /^\s*noStrays\(selfId\);$/m)],
  },
  {
    id: 'CB4',
    file: 'KobCondBidKron',
    test: T_LIFE,
    expect: ['NB29'],
    note: 'stop auction: require(t >= newArmed) (origin bound)',
    edits: [rxDel('entry settle(', /^\s*require\(t >= newArmed\);\s*$/m)],
  },
  {
    id: 'CB5',
    file: 'KobCondBidKron',
    run: { [T_LIFE]: ['NB27'], [T_NEG]: ['NB1', 'NB4'] },
    note: 'settle: continuation value >= keep',
    edits: [rxDel('entry settle(', /^\s*require\(tx\.outputs\[selfOut\]\.value >= keep\);\s*$/m)],
  },
  {
    id: 'CB6',
    file: 'KobCondBidKron',
    run: { [T_LIFE]: ['NB28'], [T_NEG]: ['NB15', 'NB16'] },
    note: 'settle: continuation script == contSpk (auction origin carried, no restart)',
    edits: [
      rxDel('entry settle(', /^\s*require\(tx\.outputs\[selfOut\]\.scriptPubKey == contSpk\(stopPrice, amountLeft - n, newArmed\)\);\s*$/m),
    ],
  },
  {
    id: 'CB7',
    file: 'KobCondBidKron',
    run: { [T_LIFE]: ['NB30c'] },
    hold: { [T_LIFE]: ['NB30'], [T_NEG]: ['NB25'] },
    note: 'update: keeper takes at most keeperTip (the continuation keeps at least in - keeperTip, floorOut); NB30 / NB25 (an escrow of exactly the budget) stay refused by the budget floor (need), NB30c (a tip funded beyond the budget) is refused by this bound only',
    edits: [rep('        int floorOut = tx.inputs[self].value - keeperTip;', '        int floorOut = tx.inputs[self].value - keeperTip - 1;')],
  },
  {
    id: 'CB8',
    file: 'KobCondBidKron',
    test: T_TRAIL,
    expect: ['NB22b'],
    note: 'trail: cap step count below the limit leg (k = min(k, kf))',
    edits: [rxDel('entry update(', /^\s*if \(kf < k\) \{ k = kf; \}\s*$/m)],
  },
  {
    id: 'CB9',
    file: 'KobCondBidKron',
    test: T_RPT,
    expect: ['NRPB13'],
    note: 'repeat: stop-leg fill refuses the entry (require(present == 0))',
    edits: [rxDel('entry settle(', /^\s*require\(present == 0\);\s*$/m)],
  },
  {
    id: 'CB10',
    file: 'KobCondBidKron',
    test: T_RPT,
    expect: ['NRPB10'],
    note: 'repeat: TP without the entry only from rptUntil',
    edits: [rxDel('entry settle(', /^\s*require\(tx\.daa >= rptUntil\);\s*$/m)],
  },
  {
    id: 'CB11',
    file: 'KobCondBidKron',
    test: T_RPT,
    expect: ['NRPB14', 'NRPB34'],
    note: 'repeat: entry merge argument names this exit and n (NRPB34: an arming update of the entry, its ev pushed as 0x08 || ev, is no merge)',
    edits: [
      rxDel('entry settle(', /^\s*require\(int\(byte\[8\]\(OpTxInputScriptSigSubstr\(pin, 1, 9\)\)\) == 0 - \(self \* MERGE_K \+ n\)\);\s*$/m),
    ],
  },
  {
    id: 'CB12',
    file: 'KobCondBidKron',
    test: T_RPT,
    expect: ['NRPB11'],
    note: 'repeat: maker profit >= proceeds - spend',
    edits: [rxDel('entry settle(', /^\s*require\(tx\.outputs\[self\]\.value >= proceeds - spend\);\s*$/m)],
  },
  {
    id: 'CB13',
    file: 'KobCondBidKron',
    test: T_RPT,
    expect: ['NRPB12'],
    note: 'repeat: continuation keep == in - proceeds - ceil(prefund of n)',
    edits: [rx('entry settle(', /keep = tx\.inputs\[self\]\.value - proceeds - quoteOf\(n, rptPre, scale - 1\);/, 'keep = 0;')],
  },
  {
    id: 'CB14',
    file: 'KobCondBidKron',
    test: T_NEG,
    expect: ['NB21', 'NB21b'],
    note: 'update: continuation script == contSpk (exact step count, no restart)',
    edits: [
      rxDel('entry update(', /^\s*require\(tx\.outputs\[selfOut\]\.scriptPubKey == contSpk\(newStop, amountLeft, newArmed\)\);\s*$/m),
    ],
  },
  {
    id: 'CB15',
    file: 'KobCondBidKron',
    test: T_NEG,
    expect: ['NB20'],
    note: 'trail: at most once per trailWait (require(this.ageDaa >= trailWait))',
    edits: [rxDel('entry update(', /^\s*require\(this\.ageDaa >= trailWait\);\s*$/m)],
  },
  // ---- KobCondBidKron, base-unit checks
  {
    id: 'CB-minfill',
    file: 'KobCondBidKron',
    test: T_MINFILL,
    expect: ['NV3CB01'],
    note: 'v3: minimum fill (n >= minFill unless n == amountLeft)',
    edits: [rxDel('entry settle(', /^\s*require\(n >= minFill \|\| n == amountLeft\);\s*$/m)],
  },
  {
    id: 'CB-spendround',
    file: 'KobCondBidKron',
    test: T_ROUND,
    expect: ['NV3CB10'],
    note: 'v3: the buy spend is rounded DOWN (the maker pays at most the floor); ceil would let the filler keep one sompi more',
    edits: [rx('entry settle(', /int spend = quoteOf\(n, legPrice \+ tip, 0\);/, 'int spend = quoteOf(n, legPrice + tip, scale - 1);')],
  },
  {
    id: 'CB-updateparent',
    file: 'KobCondBidKron',
    test: T_MERGE,
    expect: ['NV3CB41'],
    note: 'v3: an exit never arms/trails next to its repeat entry (require(OpCovInputCount(parent) == 0))',
    edits: [rxDel('entry update(', /^\s*require\(OpCovInputCount\(parent\) == 0\);\s*$/m)],
  },
  {
    id: 'CB-pin08',
    file: 'KobCondBidKron',
    run: { [T_MERGE]: ['NV3CB42'] },
    inputOnly: ['NV3CB42'], // the crafted entry fails its own 9-byte-push exec; the exit (rearm) input is what flips
    note: 'v3: the repeat entry pin starts with the 8-byte merge push (0x08); a 9-byte push whose low 8 bytes alias the merge argument passes the value check but not this one',
    edits: [rxDel('entry settle(', /^\s*require\(OpTxInputScriptSigSubstr\(pin, 0, 1\) == byte\[\]\(0x08\)\);\s*$/m)],
  },
  {
    id: 'CB-rearm-mergek',
    file: 'KobCondBidKron',
    test: T_MERGE,
    expect: ['NV3CB43'],
    note: 'v3: re-arm: n < MERGE_K (2^53), so the merge argument -(self * 2^53 + n) names this input and n (a TP fill of 2^53 + m would read as the merge of the booked exit at self + 1; the re-arm moves no tokens of its own, so the KRON amount cap does not stop it)',
    edits: [del('            require(n < MERGE_K);\n')],
  },
  // ---- KobIfdAskKron
  {
    id: 'IA1',
    file: 'KobIfdAskKron',
    run: { [T_DUST]: ['NS15b'], [T_RPT]: ['NRPB25'] },
    note: 'settle: custody holds exactly amountLeft base units (amount check)',
    edits: [rxDel('entry settle(', /^\s*require\(int\(byte\[8\]\(tin\.slice\(36, 44\)\)\) == tinAmount\);\s*$/m)],
  },
  {
    id: 'IA2',
    file: 'KobIfdAskKron',
    run: { [T_LIFE]: ['NS13', 'NS14'], [T_RPT]: ['NRPB24', 'NRPB24b'] },
    note: 'settle: noStrays(selfId, custody) call',
    edits: [rxDel('entry settle(', /^\s*noStrays\(selfId, custody\);\s*$/m)],
  },
  {
    id: 'IA2b',
    file: 'KobIfdAskKron',
    test: T_NEG,
    expect: ['KI-P3b'],
    inputOnly: ['KI-P3b'],
    note: 'noStrays: scan bound require(cnt <= MAX_TOK_IN)',
    edits: [rxDel('function noStrays', /^\s*require\(cnt <= MAX_TOK_IN\);\s*$/m)],
  },
  {
    id: 'IA3',
    file: 'KobIfdAskKron',
    run: { [T_LIFE]: ['NI22'], [T_AA]: ['NTL23'] },
    note: 'update refuses token inputs owned by the entry (touch: the evidence fill brings foreign token inputs)',
    edits: [rxDel('entry update(', /^\s*noStrays\(selfId, -1\);$/m)],
  },
  {
    id: 'IA4',
    file: 'KobIfdAskKron',
    test: T_RPT,
    expect: ['NRPB28'],
    note: 'close: require(OpCovInputCount(tokenCovId) == 0)',
    edits: [rxDel('entry close()', /^\s*require\(OpCovInputCount\(tokenCovId\) == 0\);\s*$/m)],
  },
  {
    id: 'IA5',
    file: 'KobIfdAskKron',
    test: T_RPT,
    expect: ['NRPB26'],
    note: 'close: require(amountLeft == 0)',
    edits: [rxDel('entry close()', /^\s*require\(amountLeft == 0\);\s*$/m)],
  },
  {
    id: 'IA6',
    file: 'KobIfdAskKron',
    test: T_RPT,
    expect: ['NRPB27'],
    note: 'close: not before soft expiry / idle bound',
    edits: [rxDel('entry close()', /^\s*require\(tx\.daa >= idleEnd\);\s*$/m)],
  },
  {
    id: 'IA7',
    file: 'KobIfdAskKron',
    test: T_LIFE,
    expect: ['NI23'],
    note: 'update: keeper takes at most keeperTip',
    edits: [rx('entry update(', /tx\.outputs\[c\]\.value >= tx\.inputs\[self\]\.value - keeperTip/, 'tx.outputs[c].value >= 0')],
  },
  {
    id: 'IA8',
    file: 'KobIfdAskKron',
    test: T_LIFE,
    expect: ['NI15', 'NI16', 'NI17'],
    note: 'stop entry: unarmed fill reads its trigger evidence (touch)',
    edits: [rxDel('entry settle(', /^\s*require\(touchAsk\(ev, tk\) <= entryStop\);\s*$/m)],
  },
  {
    id: 'IA8c',
    file: 'KobIfdAskKron',
    run: { [T_LIFE]: ['NI17'], [T_AF]: ['NTK19'] },
    note: 'settle, unarmed stop entry: the evidence ask quotes <= entryStop',
    edits: [rx('entry settle(', /require\(touchAsk\(ev, tk\) <= entryStop\);/, 'require(touchAsk(ev, tk) >= 0);')],
  },
  {
    id: 'TK-auc',
    file: 'KobIfdAskKron',
    test: T_LIFE,
    expect: ['NI18b'],
    note: 'sell-stop entry armed inside its fill with an auction: the fill sells at the stop (the auction opens at the trigger)',
    edits: [rxDel('if (armed == 0) {', /if \(bandDaa > 0\) \{\s*p = entryStop;\s*\}/)],
  },
  {
    id: 'IA9',
    file: 'KobIfdAskKron',
    test: T_LIFE,
    expect: ['NI21'],
    note: 'stop entry: require(entryStop >= price)',
    edits: [rxDel('entry settle(', /^\s*require\(entryStop >= price\);\s*$/m)],
  },
  {
    id: 'IA10',
    file: 'KobIfdAskKron',
    test: T_LIFE,
    expect: ['NI20'],
    note: 'minFill: require(n >= minFill || outAmount == 0)',
    edits: [rxDel('entry settle(', /^\s*require\(n >= minFill \|\| outAmount == 0\);\s*$/m)],
  },
  {
    id: 'IA11',
    file: 'KobIfdAskKron',
    run: { [T_LIFE]: ['NI18'], [T_NEG]: ['NI6'] },
    note: 'exit funded with proceeds + prefund + carrier (auction price paid)',
    edits: [rxDel('entry settle(', /^\s*require\(tx\.outputs\[exitOut\]\.value >= proceeds \+ pre \+ exitCarrier\);\s*$/m)],
  },
  {
    id: 'IA12',
    file: 'KobIfdAskKron',
    run: { [T_LIFE]: ['NI19'], [T_RPT]: ['NRPB3', 'NRPB19', 'NRPB19b', 'NRPB19c', 'NRPB19d'] },
    note: 'continuation script == contSpk (auction origin, cycle count, amount, unarmed re-arm)',
    edits: [rxDel('entry settle(', /^\s*require\(tx\.outputs\[c\]\.scriptPubKey == contSpk\(newArmed, newLeft, newRpt\)\);\s*$/m)],
  },
  {
    id: 'IA13',
    file: 'KobIfdAskKron',
    test: T_RPT,
    expect: ['NRPB6'],
    note: "booking: the exit's rptUntil counts from the entry UTXO's DAA (its last activity), never from the filler's t (the cycle dated by t instead)",
    edits: [
      rep(`                    int idleEnd = OpTxInputDaaScore(self) + MAX_IDLE;
                    xUntil`, `                    int idleEnd = t + MAX_IDLE;
                    xUntil`),
    ],
  },
  {
    id: 'IA14',
    file: 'KobIfdAskKron',
    test: T_RPT,
    expect: ['NRPB3'],
    note: 'booking: rptAmount decremented by n',
    edits: [rx('if (rptAmount > n)', /newRpt = rptAmount - n;/, 'newRpt = rptAmount;')],
  },
  {
    id: 'IA15',
    file: 'KobIfdAskKron',
    test: T_RPT,
    expect: ['NRPB7'],
    note: 'repeating entry never terminates on a fill (outAmount > 0 || rptAmount > 0)',
    edits: [rx('entry settle(', /if \(outAmount > 0 \|\| rptAmount > 0\) \{/, 'if (outAmount > 0) {')],
  },
  {
    id: 'IA16',
    file: 'KobIfdAskKron',
    test: T_RPT,
    expect: ['NRPB8'],
    note: 'sold-out repeating entry keeps the custody carrier (floor + tokenIn value)',
    edits: [rxDel('entry settle(', /^\s*floor = floor \+ tx\.inputs\[tokenIn\]\.value;\s*$/m)],
  },
  {
    id: 'IA17',
    file: 'KobIfdAskKron',
    test: T_RPT,
    hold: { [T_RPT]: ['NRPB20'] },
    note: 'merge: exit parent == this entry (part of the exit-tail comparison with rate; a plain exit also fails on rate, so removing the parent alone holds)',
    edits: [rep('byte[](0x20) + byte[](selfId) + byte[](0x08)', 'byte[](0x20) + x.slice(289, 321) + byte[](0x08)')],
  },
  {
    id: 'IA18',
    file: 'KobIfdAskKron',
    test: T_RPT,
    hold: { [T_RPT]: ['NRPB21'] },
    note: 'merge: input k is a genuine KobCondBidKron (template + P2SH check) (the crafted input also fails the exit-terms comparison, so removing the template check alone holds)',
    edits: [
      rx('entry settle(', /byte\[\] x = tplState\(k, COND_BID_PRE, EXIT_STATE_LEN, COND_BID_SUF, COND_BID_TPL\);/, 'int bxs = OpTxInputScriptSigLen(k) - (COND_BID_PRE + EXIT_STATE_LEN + COND_BID_SUF); byte[] x = OpTxInputScriptSigSubstr(k, bxs + COND_BID_PRE, bxs + COND_BID_PRE + EXIT_STATE_LEN);'),
    ],
  },
  {
    id: 'IA19',
    file: 'KobIfdAskKron',
    test: T_RPT,
    expect: ['NRPB15'],
    note: 'merge: partial buy-back, entry re-armed with ceil(prefund of m)',
    edits: [rx('entry settle(', /floor = tx\.inputs\[self\]\.value \+ quoteOf\(m, prefund, scale - 1\);/, 'floor = 0;')],
  },
  {
    id: 'IA20',
    file: 'KobIfdAskKron',
    test: T_RPT,
    expect: ['NRPB16'],
    note: 'merge: sell-out leftovers come back (floor with the exit value)',
    edits: [rep('if (all > floor) { floor = all; }', 'floor = 0;')],
  },
  {
    id: 'IA21',
    file: 'KobIfdAskKron',
    test: T_RPT,
    expect: ['NRPB16b', 'NRPB16c'],
    note: 'merge: custody carrier kept (tokOut value >= keepCarrier)',
    edits: [rxDel('entry settle(', /^\s*require\(tx\.outputs\[tokOut\]\.value >= keepCarrier\);\s*$/m)],
  },
  {
    id: 'IA22',
    file: 'KobIfdAskKron',
    test: T_RPT,
    expect: ['NRPB17', 'NRPB18'],
    note: 'token output pin (custody / remainder / refund state: owner, amount, type)',
    edits: [rxDel('// Pin the only token output', /require\(tx\.outputs\[outIdx\]\.scriptPubKey == [\s\S]*?\)\)\);/)],
  },
  {
    id: 'IA23',
    file: 'KobIfdAskKron',
    test: T_RPT,
    expect: ['NRPB19d'],
    note: 'merge into an empty stop entry re-arms unarmed (newArmed = 0)',
    edits: [rxDel(`if (amountLeft == 0) {
                    newArmed`, /^\s*newArmed = 0;\s*$/m)],
  },
  {
    id: 'IA24',
    file: 'KobIfdAskKron',
    run: { [T_RPT]: ['NRPB1', 'NRPB2', 'NRPB4', 'NRPB4b', 'NRPB5'], [T_NEG]: ['NI1', 'NI2', 'NI2b', 'NI3', 'NI3b', 'NI5'] },
    note: 'booking, both binds of the exit removed: exit script equality AND exit genesis id (NI4 is rejected by the covenant rules independently of both)',
    edits: [
      rxDel('entry settle(', /^\s*require\(tx\.outputs\[exitOut\]\.scriptPubKey == exitSpk\);\s*$/m),
      rxDel('entry settle(', /^\s*require\(OpOutputCovenantId\(exitOut\) == blake2bWithKey\([\s\S]*?byte\[\]\("CovenantID"\)\s*\)\);\s*$/m),
    ],
  },
  {
    id: 'IA24a',
    file: 'KobIfdAskKron',
    hold: { [T_RPT]: ['NRPB1', 'NRPB4', 'NRPB5'], [T_NEG]: ['NI1', 'NI2', 'NI2b'] },
    note: 'ONLY the exit script equality removed: the genesis id binds the exit script too (defence in depth)',
    edits: [rxDel('entry settle(', /^\s*require\(tx\.outputs\[exitOut\]\.scriptPubKey == exitSpk\);\s*$/m)],
  },
  {
    id: 'IA24b',
    file: 'KobIfdAskKron',
    run: { [T_NEG]: ['NI3', 'NI3b', 'NI5'] },
    hold: { [T_RPT]: ['NRPB1', 'NRPB4', 'NRPB5'], [T_NEG]: ['NI1', 'NI2', 'NI2b'] },
    note: 'ONLY the exit genesis id removed: double / aliased / attacker-authorised exits are accepted; the script equality still binds the tampered / plain / altered exits',
    edits: [rxDel('entry settle(', /^\s*require\(OpOutputCovenantId\(exitOut\) == blake2bWithKey\([\s\S]*?byte\[\]\("CovenantID"\)\s*\)\);\s*$/m)],
  },
  // ---- KobIfdAskKron, base-unit checks
  {
    id: 'IA-minfill',
    file: 'KobIfdAskKron',
    test: T_MINFILL,
    expect: ['NV3IA01'],
    note: 'v3: minimum fill (n >= minFill unless the fill sells out)',
    edits: [rxDel('entry settle(', /^\s*require\(n >= minFill \|\| outAmount == 0\);\s*$/m)],
  },
  {
    id: 'IA-procround',
    file: 'KobIfdAskKron',
    test: T_ROUND,
    expect: ['NV3IA10'],
    note: 'v3: the exit proceeds are rounded UP (ceil, the maker receives at least the exact value)',
    edits: [rx('entry settle(', /int proceeds = quoteOf\(n, p - tip, scale - 1\);/, 'int proceeds = quoteOf(n, p - tip, 0);')],
  },
  {
    id: 'IA-preround',
    file: 'KobIfdAskKron',
    test: T_ROUND,
    expect: ['NV3IA11'],
    note: 'v3: the exit prefund is rounded UP (ceil)',
    edits: [rx('entry settle(', /int pre = quoteOf\(n, prefund, scale - 1\);/, 'int pre = quoteOf(n, prefund, 0);')],
  },
  {
    id: 'IA-mergeround',
    file: 'KobIfdAskKron',
    test: T_ROUND,
    expect: ['NV3IA12'],
    note: 'v3: a re-arming buy-back returns at least ceil(prefund of m) to the entry',
    edits: [
      rx('entry settle(', /floor = tx\.inputs\[self\]\.value \+ quoteOf\(m, prefund, scale - 1\);/, 'floor = tx.inputs[self].value + quoteOf(m, prefund, 0);'),
    ],
  },
  {
    id: 'IA-pricetip',
    file: 'KobIfdAskKron',
    test: T_TIP,
    expect: ['NV3IA21'],
    note: 'v3: a sell entry requires price >= tip (so p >= price >= tip; a booked rptPrice = price - tip is never negative)',
    edits: [rxDel('entry settle(', /^\s*require\(price >= tip\);\s*$/m)],
  },
  {
    id: 'IA-k08',
    file: 'KobIfdAskKron',
    run: { [T_MERGE]: ['NV3IA40'] },
    inputOnly: ['NV3IA40'], // the crafted exit fails its own 9-byte-push exec; the entry (merge) input is what flips
    hold: { [T_RPT]: ['NRPB32'] }, // a cancelled exit is still refused by the value check (== m)
    note: 'v3: the booked exit at k starts with the 8-byte fill push (0x08); a 9-byte push whose low 8 bytes alias m passes the value check and the exit-terms comparison but not this one',
    edits: [rxDel('entry settle(', /^\s*require\(OpTxInputScriptSigSubstr\(k, 0, 1\) == byte\[\]\(0x08\)\);\s*$/m)],
  },
  {
    id: 'IA-merge-scale',
    file: 'KobIfdAskKron',
    test: T_RPT,
    expect: ['NRPB36'],
    note: "v3: the merge requires the committed exit to quote at the entry's scale (exitState [118..126); an exit at scale 999 refused: the two would round the merge differently)",
    edits: [del('                require(int(byte[8](st.slice(118, 126))) == scale);\n')],
  },
  // ---- further checks of KobIfdAskKron
  {
    id: 'FXL3c',
    file: 'KobIfdAskKron',
    test: T_RPT,
    expect: ['NRPB29'],
    note: 'the merge requires the exit terms [0..190) (maker, legs) to be the committed exitState',
    edits: [rxDel('entry settle(', /^\s*require\(x\.slice\(0, 190\) == st\.slice\(0, 190\)\);\s*$/m)],
  },
  {
    id: 'FXL3d',
    file: 'KobIfdAskKron',
    test: T_RPT,
    expect: ['NRPB30'],
    note: 'the merge requires parent = this entry, rptPrice and rptPre = its own (exit tail [288..340))',
    edits: [rxDel('int rate = price - tip;', /^\s*require\(x\.slice\(288, 340\) == [\s\S]*?\);$/m)],
  },
  {
    id: 'FXL3e',
    file: 'KobIfdAskKron',
    test: T_RPT,
    expect: ['NRPB33'],
    inputOnly: ['NRPB33'], // v3: the exit's update also fails its own parent guard; the entry (merge) input is what flips
    hold: { [T_RPT]: ['NRPB32'] }, // v3: a cancelled exit (65-byte sig push) is also refused by the 0x08 first-byte check
    note: 'the merge requires the exit to run its settle with n = m (sigscript [1..9)); NRPB33: an arming update of the exit whose ev is pushed as 0x08 || ev is no settle',
    edits: [rxDel('entry settle(', /^\s*require\(int\(byte\[8\]\(OpTxInputScriptSigSubstr\(k, 1, 9\)\)\) == m\);\s*$/m)],
  },
  {
    id: 'FXL3f',
    file: 'KobIfdAskKron',
    test: T_RPT,
    expect: ['NRPB31'],
    note: 'a sell-out merge never costs the entry (floor = max(prefund, exit value - proceeds))',
    edits: [rep('if (all > floor) { floor = all; }', 'floor = all;')],
  },
  // ---- touch trigger: KobCondBidKron touchBid (buy-stop leg armed inside its fill) and touch
  // (update: arm / trail)
  ...touchMutations({
    prefix: 'TB',
    file: 'KobCondBidKron',
    fn: 'function touchBid(int ev) : int {',
    what: 'touchBid (settle, buy-stop leg)',
    runs: {
      push08: { [T_BS]: ['NTB10'] },
      npos: { run: { [T_BS]: ['NTB11b'] }, inputOnly: ['NTB11b'] },
      tpl: { [T_BS]: ['NTB17'] },
      p2sh: { [T_BS]: ['NTB18'] },
      token: { [T_BS]: ['NTB07'] },
      scale: { [T_BS]: ['NTB08'] },
      mintouch: { [T_BS]: ['NTB09'] },
      slope: { [T_BS]: ['NTB05'] },
      cltv: { [T_BS]: ['NTB01', 'NTB03', 'NTB04'] },
      interval: { [T_BS]: ['NTB04'] },
      ivpos: { [T_BS]: ['NTB04n2', 'NTB04n3'] },
      active: { [T_BS]: ['NTB03'] },
    },
  }),
  {
    id: 'TB-rule',
    file: 'KobCondBidKron',
    run: { [T_BS]: ['NTB19'], [T_NEG]: ['NB13'] },
    note: 'settle, unarmed buy-stop leg: the evidence bid quotes >= stopPrice',
    edits: [rxDel('    entry settle(', /^\s*require\(rp >= stopPrice\);$/m)],
  },
  ...touchMutations({
    prefix: 'TV',
    file: 'KobCondBidKron',
    fn: 'function touch(int ev, int tk) : (int, int) {',
    what: 'touch (update: arm on a bid, trail on an ask)',
    runs: {
      push08: { [T_BA]: ['NTV10', 'NTV11'], [T_BT]: ['NTW10'] },
      npos: { [T_BT]: ['NTW11'] },
      tpl: { [T_BA]: ['NTV17'], [T_BT]: ['NTW17'] },
      p2sh: { [T_BA]: ['NTV18'], [T_BT]: ['NTW18'] },
      token: { [T_BA]: ['NTV07'], [T_BT]: ['NTW07b'] },
      scale: { [T_BA]: ['NTV08'], [T_BT]: ['NTW08'] },
      mintouch: { [T_BA]: ['NTV09'], [T_BT]: ['NTW09'] },
      slope: { [T_BA]: ['NTV05'], [T_BT]: ['NTW05'] },
      cltv: { [T_BA]: ['NTV01', 'NTV03', 'NTV04'], [T_BT]: ['NTW01', 'NTW02', 'NTW03', 'NTW04'] },
      interval: { [T_BA]: ['NTV04'], [T_BT]: ['NTW04'] },
      ivpos: { [T_BA]: ['NTV04n2', 'NTV04n3'], [T_BT]: ['NTW04n2', 'NTW04n3'] },
      active: { [T_BA]: ['NTV03'], [T_BT]: ['NTW03'] },
      tokdaa: { [T_BT]: ['NTW02'] },
      tkcov: { [T_BT]: ['NTW02b'] },
      owner: { [T_BT]: ['NTW15', 'NTW16'] },
      tktpl: { run: { [T_BT]: ['NTW02c'] }, inputOnly: ['NTW02c'] },
      tkp2sh: { run: { [T_BT]: ['NTW02d'] }, inputOnly: ['NTW02d'] },
    },
  }),
  {
    id: 'TV-rule',
    file: 'KobCondBidKron',
    test: T_BA,
    expect: ['NTV19'],
    note: 'update, arm: the evidence bid quotes >= stopPrice',
    edits: [rxDel('    entry update(int ev, int tk) {', /^\s*require\(rp >= stopPrice\);$/m)],
  },
  {
    id: 'TW-k',
    file: 'KobCondBidKron',
    test: T_BT,
    expect: ['NTW19', 'NTW19b'],
    note: 'update, trail: the evidence ask justifies k >= 1 steps (k = 0 drains keeperTip and resets trailWait, k < 0 moves the stop up)',
    edits: [del('            require(k >= 1);\n')],
  },
  {
    id: 'TW-step',
    file: 'KobCondBidKron',
    hold: { [T_NEG]: ['NB24'], [T_BA]: ['NTV06'] },
    note: 'update, trail: trailStep > 0 (a non-trailing order divides by trailStep = 0 and fails anyway)',
    edits: [del('            require(trailStep > 0);\n')],
  },
  {
    id: 'TV-armed',
    file: 'KobCondBidKron',
    test: T_NEG,
    expect: ['NB19'],
    note: 'update only while unarmed',
    edits: [rxDel('    entry update(int ev, int tk) {', /^\s*require\(armed == 0\);$/m)],
  },
  // ---- touch trigger: KobIfdAskKron touchAsk (sell-stop entry armed inside its fill or by update)
  ...touchMutations({
    prefix: 'TK',
    file: 'KobIfdAskKron',
    fn: 'function touchAsk(int ev, int tk) : int {',
    what: 'touchAsk (sell-stop entry)',
    runs: {
      push08: { [T_AF]: ['NTK10'], [T_AA]: ['NTL10'] },
      npos: { [T_AF]: ['NTK11'], [T_AA]: ['NTL11'] },
      tpl: { [T_AF]: ['NTK17'], [T_AA]: ['NTL17'] },
      p2sh: { [T_AF]: ['NTK18'], [T_AA]: ['NTL18'] },
      token: { [T_AF]: ['NTK07b'], [T_AA]: ['NTL07b'] },
      scale: { [T_AF]: ['NTK08'], [T_AA]: ['NTL08'] },
      mintouch: { [T_AF]: ['NTK09'], [T_AA]: ['NTL09'] },
      slope: { [T_AF]: ['NTK05'], [T_AA]: ['NTL05'] },
      cltv: { [T_AF]: ['NTK01', 'NTK02', 'NTK03', 'NTK04'], [T_AA]: ['NTL01', 'NTL02', 'NTL03', 'NTL04'] },
      interval: { [T_AF]: ['NTK04'], [T_AA]: ['NTL04'] },
      ivpos: { [T_AF]: ['NTK04n2', 'NTK04n3'], [T_AA]: ['NTL04n2', 'NTL04n3'] },
      active: { [T_AF]: ['NTK03'], [T_AA]: ['NTL03'] },
      tokdaa: { [T_AF]: ['NTK02'], [T_AA]: ['NTL02'] },
      tkcov: { [T_AF]: ['NTK02b'], [T_AA]: ['NTL02b'] },
      owner: { [T_AF]: ['NTK15', 'NTK16'], [T_AA]: ['NTL15', 'NTL16'] },
      tktpl: { run: { [T_AF]: ['NTK02c'], [T_AA]: ['NTL02c'] }, inputOnly: ['NTK02c', 'NTL02c'] },
      tkp2sh: { run: { [T_AF]: ['NTK02d'], [T_AA]: ['NTL02d'] }, inputOnly: ['NTK02d', 'NTL02d'] },
    },
  }),
  {
    id: 'TL-rule',
    file: 'KobIfdAskKron',
    test: T_AA,
    expect: ['NTL19'],
    note: 'update: the evidence ask quotes <= entryStop',
    edits: [rx('    entry update(int ev, int tk) {', /require\(touchAsk\(ev, tk\) <= entryStop\);/, 'require(touchAsk(ev, tk) >= 0);')],
  },
  {
    id: 'TL-amount',
    file: 'KobIfdAskKron',
    test: T_AA,
    expect: ['NTL24'],
    note: 'update: the entry has base units to fill (an empty repeating entry would pay keeperTip for a useless arm)',
    edits: [rxDel('    entry update(int ev, int tk) {', /^\s*require\(amountLeft > 0\);$/m)],
  },
  {
    id: 'TL-limit',
    file: 'KobIfdAskKron',
    test: T_AA,
    expect: ['NTL25'],
    note: "update: the stop is on the limit's side (entryStop >= price; else no fill can follow the arm)",
    edits: [rxDel('    entry update(int ev, int tk) {', /^\s*require\(entryStop >= price\);$/m)],
  },
  {
    id: 'TL-origin',
    file: 'KobIfdAskKron',
    test: T_RPT,
    expect: ['NRPB35'],
    note: 'merge into an entry armed by update (armed 1, band): the continuation records the band origin (else the auction restarts)',
    edits: [rep('if (armed == 1 && bandDaa > 0) {', 'if (armed == 1 && bandDaa < 0) {')],
  },
  // ---- the refund of an empty (repeating) entry
  {
    id: 'IA-refund-held',
    file: 'KobIfdAskKron',
    test: 'kron_empty_repeating_ifda_refund_is_refused',
    expect: ['SR2'],
    inputOnly: ['SR2'],
    note: 'refund (settle nb = 0) only while tokens are held: an empty repeating entry with a zero-amount custody would pin no output, so close() is its end (inputOnly: whether the KRON program itself takes the zero-amount custody is not what this check decides)',
    edits: [rxDel('    entry settle(byte[8] nb, int tokenIn,', /^\s*require\(amountLeft > 0\);$/m)],
  },
  // ---- every remaining require of KobCondBidKron / KobIfdAskKron (AU-KCB-*, AU-KIA-*)
  { id: "AU-KCB-1", file: "KobCondBidKron", run: { [T_BS]: ["NTB18"], [T_BA]: ["NTV18"], [T_BT]: ["NTW18"] }, note: "tplState: the evidence UTXO is the P2SH of the redeem script it pushes (both evidence readers: touchBid, touch)", edits: [del("        require(tx.inputs[idx].scriptPubKey == byte[](new ScriptPubKeyP2SHFromRedeemScript(rs)));\n")] },
  { id: "AU-KCB-2", file: "KobCondBidKron", run: { [T_BS]: ["NTB17"], [T_BA]: ["NTV17"], [T_BT]: ["NTW17"] }, note: "tplState: the evidence's template hash (a real order's state under another template)", edits: [del("        require(blake3(byte[](pre as byte[8]) + rs.slice(0, pre) + byte[](suf as byte[8]) + rs.slice(pre + stLen, size)) == tpl);\n")] },
  { id: "AU-KCB-S0", file: "KobCondBidKron", run: { [T_AU_CB]: ["NAU-KCBS0"] }, note: "noStrays scan slot 0: a stray of the conditional buy at token slot 0 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x0, e0, e0 + 32)) != me);", 'require(true);')] },
  { id: "AU-KCB-S1", file: "KobCondBidKron", run: { [T_AU_CB]: ["NAU-KCBS1"] }, note: "noStrays scan slot 1: a stray of the conditional buy at token slot 1 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x1, e1, e1 + 32)) != me);", 'require(true);')] },
  { id: "AU-KCB-S2", file: "KobCondBidKron", run: { [T_AU_CB]: ["NAU-KCBS2"] }, note: "noStrays scan slot 2: a stray of the conditional buy at token slot 2 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x2, e2, e2 + 32)) != me);", 'require(true);')] },
  { id: "AU-KCB-S3", file: "KobCondBidKron", run: { [T_AU_CB]: ["NAU-KCBS3"] }, note: "noStrays scan slot 3: a stray of the conditional buy at token slot 3 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x3, e3, e3 + 32)) != me);", 'require(true);')] },
  { id: "AU-KCB-3", file: "KobCondBidKron", run: { [T_AU_CB]: ["NAU-KCB01"] }, note: "settle: the order is the only input of its covenant id (a sibling UTXO of the id beside the fill)", edits: [rep("        int n = int(nb);\n        int self = this.activeInputIndex;\n        byte[32] selfId = OpInputCovenantId(self);\n        require(OpCovInputCount(selfId) == 1);\n", "        int n = int(nb);\n        int self = this.activeInputIndex;\n        byte[32] selfId = OpInputCovenantId(self);\n")] },
  { id: "AU-KCB-4", file: "KobCondBidKron", run: { [T_AU_CB]: ["NAU-KCB02"] }, note: "settle: no fill before activeFrom", edits: [rep("        noStrays(selfId);\n        require(tx.daa >= activeFrom);\n", "        noStrays(selfId);\n")] },
  { id: "AU-KCB-5", file: "KobCondBidKron", hold: { [T_AU_IA]: ["NAU-KIA32"] }, note: "settle n > 0: a zero fill delivers a zero-amount token output the KRON program refuses (amounts 1..1e9); on the re-arm path (no delivery) the entry's merge refuses m = 0 (NAU-KIA32 stays refused at the entry); AU-KCB-5x removes both", edits: [rep("        require(tx.daa >= activeFrom);\n        require(n > 0);\n", "        require(tx.daa >= activeFrom);\n")] },
  { id: "AU-KCB-5x", file: "KobCondBidKron", run: { [T_AU_IA]: ["NAU-KIA32","NAU-KIA33"] }, note: "the exit's n > 0 and the entry's m > 0 removed together: a booked exit (minFill 0) settles n = 0 and its entry merges m = 0 (both continue unchanged: a no-op merge resetting both UTXO ages)", edits: [rep("        require(tx.daa >= activeFrom);\n        require(n > 0);\n", "        require(tx.daa >= activeFrom);\n")], also: [{ file: "KobIfdAskKron", edits: [del("                require(m > 0);\n")] }] },
  { id: "AU-KCB-6", file: "KobCondBidKron", run: { [T_NEG]: ["NB14"] }, note: "settle: n <= amountLeft (a fill of 4001 from an order of 4000 terminates it)", edits: [del("        require(n <= amountLeft);\n")] },
  { id: "AU-KCB-7", file: "KobCondBidKron", run: { [T_AU_CB]: ["NAU-KCB03"] }, note: "settle: scale > 0 (hostile field: at a negative scale the spend is negative)", edits: [rep("        require(n >= minFill || n == amountLeft);\n        require(scale > 0);\n", "        require(n >= minFill || n == amountLeft);\n")] },
  { id: "AU-KCB-8", file: "KobCondBidKron", run: { [T_AU_CB]: ["NAU-KCB04"] }, note: "settle: tip >= 0 (hostile field: the order would pay below its leg price)", edits: [del("        require(tip >= 0);\n")] },
  { id: "AU-KCB-9", file: "KobCondBidKron", run: { [T_AU_CB]: ["NAU-KCB05"] }, note: "settle: deliveryCarrier >= 0 (hostile field: the delivery carries nothing)", edits: [del("        require(deliveryCarrier >= 0);\n")] },
  { id: "AU-KCB-10", file: "KobCondBidKron", run: { [T_NEG]: ["NB6"] }, note: "limit leg only when the order has one (tpPrice > 0; a stop-only order would buy at the tip alone)", edits: [del("            require(tpPrice > 0);\n")] },
  { id: "AU-KCB-11", file: "KobCondBidKron", run: { [T_AU_CB]: ["NAU-KCB06"] }, note: "leg is 0 or 1 (leg 2 is no leg)", edits: [del("            require(leg == 1);\n")] },
  { id: "AU-KCB-12", file: "KobCondBidKron", run: { [T_AU_CB]: ["NAU-KCB07"] }, note: "stop leg only when the order has one (stopPrice > 0; a limit-only order would buy at price 0 after any bid fill)", edits: [del("            require(stopPrice > 0);\n")] },
  { id: "AU-KCB-13", file: "KobCondBidKron", run: { [T_AU_CB]: ["NAU-KCB08"] }, note: "slipBps >= 0 (hostile field: a negative band buys below the stop)", edits: [del("            require(slipBps >= 0);\n")] },
  { id: "AU-KCB-14", file: "KobCondBidKron", run: { [T_NEG]: ["NB26"] }, note: "slipBps <= 10000 (band at most 100%)", edits: [del("            require(slipBps <= 10000);\n")] },
  { id: "AU-KCB-15", file: "KobCondBidKron", run: { [T_AU_CB]: ["NAU-KCB09"] }, note: "stop auction: tx.daa >= t (CLTV proves the auction time; a later t is a higher buy price)", edits: [del("                    require(tx.daa >= t);\n")] },
  { id: "AU-KCB-16", file: "KobCondBidKron", run: { [T_AU_CB]: ["NAU-KCB10"] }, note: "stopPrice <= MAX_STOP (the band product fits; with a zero band an order above it would fill)", edits: [del("            require(stopPrice <= MAX_STOP);\n")] },
  { id: "AU-KCB-17", file: "KobCondBidKron", run: { [T_AU_CB]: ["NAU-KCB11"] }, note: "re-arm: the maker's profit goes to P2PK(maker) at output i", edits: [del("            require(tx.outputs[self].scriptPubKey == byte[](new ScriptPubKeyP2PK(maker)));\n")] },
  { id: "AU-KCB-18", file: "KobCondBidKron", run: { [T_AU_CB]: ["NAU-KCB12"] }, note: "the delivery template is read from a token input of this token (a same-program source of another covenant gains nothing: the bytes are hash-pinned; the check pins the source)", edits: [del("            require(OpInputCovenantId(tokenTplIn) == tokenCovId);\n")] },
  { id: "AU-KCB-19", file: "KobCondBidKron", run: { [T_AU_CB]: ["NAU-KCB13"] }, note: "the delivery template's hash is the token's (a planted look-alike would give the maker an anyone-can-spend fake)", edits: [del("            require(blake3(byte[](tplPrefixLen as byte[8]) + tpre + byte[](tplSuffixLen as byte[8]) + tsuf) == tokenTplHash);\n")] },
  { id: "AU-KCB-20", file: "KobCondBidKron", run: { [T_NEG]: ["NB18","KB-A1","KB-A3","KB-A4"] }, note: "(KB-A2 / KB-A5 / KB-A6 flip at this input only: the KRON program refuses their delivery state itself) positional delivery: output i is the holder of exactly n base units owned by the maker (id_type 3, not a minter)", edits: [del("            require(tx.outputs[self].scriptPubKey == byte[](new ScriptPubKeyP2SHFromRedeemScript(\n                tpre + byte[](0x20) + byte[](byte[32](maker)) + byte[](0x01) + byte[](deliveryType) + byte[](0x08)\n                    + byte[](nb) + byte[](0x0100) + tsuf\n            )));\n")] },
  { id: "AU-KCB-21", file: "KobCondBidKron", run: { [T_AU_CB]: ["NAU-KCB14"] }, note: "the delivery is bound to the token covenant (an unbound copy of the holder script delivers nothing)", edits: [del("            require(OpOutputCovenantId(self) == tokenCovId);\n")] },
  { id: "AU-KCB-22", file: "KobCondBidKron", run: { [T_AU_CB]: ["NAU-KCB15"] }, note: "continuation: exactly one output bound to the order's id", edits: [del("            require(OpCovOutputCount(selfId) == 1);\n")] },
  { id: "AU-KCB-23", file: "KobCondBidKron", run: { [T_NEG]: ["NB2"] }, note: "continuation: the delivery keeps the delivery carrier", edits: [rep("            require(tx.outputs[selfOut].value >= keep);\n            if (!rearm) {\n                require(tx.outputs[self].value >= deliveryCarrier);\n            }\n", "            require(tx.outputs[selfOut].value >= keep);\n")] },
  { id: "AU-KCB-24", file: "KobCondBidKron", run: { [T_AU_CB]: ["NAU-KCB16"], [T_BR]: ["NBR15"] }, note: "termination: no output bound to the order's id", edits: [del("            require(OpCovOutputCount(selfId) == 0);\n")] },
  { id: "AU-KCB-25", file: "KobCondBidKron", run: { [T_AU_CB]: ["NAU-KCB17"], [T_BR]: ["NBR08"] }, note: "termination without a refund (rem < REFUND_MIN): everything not spent rides on the delivery", edits: [del("                require(tx.outputs[self].value >= left);\n")] },
  { id: "AU-KCB-26", file: "KobCondBidKron", run: { [T_AU_CB]: ["NAU-KCB18"] }, note: "update: the order is the only input of its covenant id", edits: [rep("    entry update(int ev, int tk) {\n        // Row 1: native lane only (KIP-21 user lanes are refused), for every entry.\n        require(OpTxSubnetId() == byte[20](byte[](0 as byte[8]) + byte[](0 as byte[8]) + byte[](0 as byte[4])));\n        int self = this.activeInputIndex;\n        byte[32] selfId = OpInputCovenantId(self);\n        require(OpCovInputCount(selfId) == 1);\n", "    entry update(int ev, int tk) {\n        // Row 1: native lane only (KIP-21 user lanes are refused), for every entry.\n        require(OpTxSubnetId() == byte[20](byte[](0 as byte[8]) + byte[](0 as byte[8]) + byte[](0 as byte[4])));\n        int self = this.activeInputIndex;\n        byte[32] selfId = OpInputCovenantId(self);\n")] },
  { id: "AU-KCB-27", file: "KobCondBidKron", run: { [T_AU_CB]: ["NAU-KCB19"] }, note: "update: only an order with a stop leg arms (a limit-only order would pay keeperTip for nothing)", edits: [rep("        require(armed == 0);\n        require(stopPrice > 0);\n", "        require(armed == 0);\n")] },
  { id: "AU-KCB-28", file: "KobCondBidKron", run: { [T_AU_CB]: ["NAU-KCB20"] }, note: "update: keeperTip >= 0 (hostile field)", edits: [del("        require(keeperTip >= 0);\n")] },
  { id: "AU-KCB-29", file: "KobCondBidKron", run: { [T_AU_CB]: ["NAU-KCB21"] }, note: "update: no arm / trail before activeFrom", edits: [rep("        require(keeperTip >= 0);\n        require(tx.daa >= activeFrom);\n", "        require(keeperTip >= 0);\n")] },
  { id: "AU-KCB-30", file: "KobCondBidKron", run: { [T_AU_CB]: ["NAU-KCB22"] }, note: "update: exactly one output bound to the order's id", edits: [rep("        }\n        require(OpCovOutputCount(selfId) == 1);\n", "        }\n")] },
  { id: "AU-KCB-31", file: "KobCondBidKron", run: { [T_NEG]: ["NB25"], [T_LIFE]: ["NB30","NB30b","NB30c"] }, note: "update: the continuation keeps floorOut (the budget, and at most keeperTip to the keeper)", edits: [del("        require(tx.outputs[selfOut].value >= floorOut);\n")] },
  { id: "AU-KCB-32", file: "KobCondBidKron", run: { [T_NEG]: ["X-NC1"] }, note: "cancel: SIGHASH_ALL only", edits: [del("        require(sb[64] == SIGHASH_ALL);\n")] },
  { id: "AU-KCB-33", file: "KobCondBidKron", run: { [T_NEG]: ["X-NC2"] }, note: "cancel: the maker's signature", edits: [del("        require(checkSig(s, maker));\n")] },
  { id: "AU-KCB-34", file: "KobCondBidKron", run: { [T_NEG]: ["X-NC3","X-NC4"] }, note: "refund only once due: min(expiryDaa, 90 days idle)", edits: [del("        require(tx.daa >= idleEnd);\n")] },
  { id: "AU-KCB-35", file: "KobCondBidKron", run: { [T_AU_CB]: ["NAU-KCB23"] }, note: "refund: the order is the only input of its covenant id", edits: [rep("        require(tx.daa >= idleEnd);\n        byte[32] selfId = OpInputCovenantId(self);\n        require(OpCovInputCount(selfId) == 1);\n", "        require(tx.daa >= idleEnd);\n        byte[32] selfId = OpInputCovenantId(self);\n")] },
  { id: "AU-KCB-36", file: "KobCondBidKron", run: { [T_AU_CB]: ["NAU-KCB24"] }, note: "refund: no output bound to the order's id (a keeper's UTXO of the id would own every later stray)", edits: [rep("        require(OpCovInputCount(tokenCovId) == 0);\n        require(OpCovOutputCount(selfId) == 0);\n", "        require(OpCovInputCount(tokenCovId) == 0);\n")] },
  { id: "AU-KCB-37", file: "KobCondBidKron", run: { [T_NEG]: ["X-NC7"] }, note: "refund: output i pays P2PK(maker)", edits: [rep("        require(refundTip >= 0);\n        require(tx.outputs[self].scriptPubKey == byte[](new ScriptPubKeyP2PK(maker)));\n", "        require(refundTip >= 0);\n")] },
  { id: "AU-KCB-38", file: "KobCondBidKron", run: { [T_NEG]: ["X-NC6"] }, note: "refund: the maker gets the escrow minus at most refundTip", edits: [del("        require(tx.outputs[self].value + refundTip >= tx.inputs[self].value);\n")] },
  { id: "AU-KCB-39", file: "KobCondBidKron", hold: { [T_AU_CB]: ["NAU-KCB25"] }, note: "update: scale > 0. DEFENCE IN DEPTH: the evidence must quote at the same (negative) scale, and the evidence KobAskKron refuses its own negative scale (NAU-KCB25, judged at the evidence input); AU-KCB-39x removes both", edits: [rep("        }\n        require(scale > 0);\n", "        }\n")] },
  { id: "AU-KCB-39x", file: "KobCondBidKron", run: { [T_AU_CB]: ["NAU-KCB25"] }, note: "update scale > 0 and the evidence KobAskKron's scale > 0 removed together: at scale -1000 the keeper takes keeperTip out of the buying budget", edits: [rep("        }\n        require(scale > 0);\n", "        }\n")], also: [{ file: "KobAskKron", edits: [del("            require(scale > 0);\n")] }] },
  { id: "AU-KIA-1", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIA01"] }, note: "tplRs: the custody input is the P2SH of the holder script it pushes (a planted UTXO of the token covenant id)", edits: [rep("    function tplRs(int idx, int pre, int stLen, int suf, byte[32] tpl) : byte[] {\n        int size = pre + stLen + suf;\n        int base = OpTxInputScriptSigLen(idx) - size;\n        byte[] rs = OpTxInputScriptSigSubstr(idx, base, base + size);\n        require(tx.inputs[idx].scriptPubKey == byte[](new ScriptPubKeyP2SHFromRedeemScript(rs)));\n", "    function tplRs(int idx, int pre, int stLen, int suf, byte[32] tpl) : byte[] {\n        int size = pre + stLen + suf;\n        int base = OpTxInputScriptSigLen(idx) - size;\n        byte[] rs = OpTxInputScriptSigSubstr(idx, base, base + size);\n")] },
  { id: "AU-KIA-2", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIA02"] }, hold: { [T_NEG]: ["KI-A9"] }, note: "(KI-A9, the custody under the other pinned KRON program, stays refused by another custody check; held) tplRs: the custody's template is the token's (a planted P2SH of a look-alike; the other pinned KRON program)", edits: [rep("    function tplRs(int idx, int pre, int stLen, int suf, byte[32] tpl) : byte[] {\n        int size = pre + stLen + suf;\n        int base = OpTxInputScriptSigLen(idx) - size;\n        byte[] rs = OpTxInputScriptSigSubstr(idx, base, base + size);\n        require(tx.inputs[idx].scriptPubKey == byte[](new ScriptPubKeyP2SHFromRedeemScript(rs)));\n        require(blake3(byte[](pre as byte[8]) + rs.slice(0, pre) + byte[](suf as byte[8]) + rs.slice(pre + stLen, size)) == tpl);\n", "    function tplRs(int idx, int pre, int stLen, int suf, byte[32] tpl) : byte[] {\n        int size = pre + stLen + suf;\n        int base = OpTxInputScriptSigLen(idx) - size;\n        byte[] rs = OpTxInputScriptSigSubstr(idx, base, base + size);\n        require(tx.inputs[idx].scriptPubKey == byte[](new ScriptPubKeyP2SHFromRedeemScript(rs)));\n")] },
  { id: "AU-KIA-3", file: "KobIfdAskKron", run: { [T_AF]: ["NTK18"], [T_AA]: ["NTL18"] }, note: "tplState: the evidence UTXO is the P2SH of the redeem script it pushes", edits: [rep("    function tplState(int idx, int pre, int stLen, int suf, byte[32] tpl) : byte[] {\n        int size = pre + stLen + suf;\n        int base = OpTxInputScriptSigLen(idx) - size;\n        byte[] rs = OpTxInputScriptSigSubstr(idx, base, base + size);\n        require(tx.inputs[idx].scriptPubKey == byte[](new ScriptPubKeyP2SHFromRedeemScript(rs)));\n", "    function tplState(int idx, int pre, int stLen, int suf, byte[32] tpl) : byte[] {\n        int size = pre + stLen + suf;\n        int base = OpTxInputScriptSigLen(idx) - size;\n        byte[] rs = OpTxInputScriptSigSubstr(idx, base, base + size);\n")] },
  { id: "AU-KIA-4", file: "KobIfdAskKron", run: { [T_AF]: ["NTK17"], [T_AA]: ["NTL17"] }, note: "tplState: the evidence's template hash", edits: [rep("    function tplState(int idx, int pre, int stLen, int suf, byte[32] tpl) : byte[] {\n        int size = pre + stLen + suf;\n        int base = OpTxInputScriptSigLen(idx) - size;\n        byte[] rs = OpTxInputScriptSigSubstr(idx, base, base + size);\n        require(tx.inputs[idx].scriptPubKey == byte[](new ScriptPubKeyP2SHFromRedeemScript(rs)));\n        require(blake3(byte[](pre as byte[8]) + rs.slice(0, pre) + byte[](suf as byte[8]) + rs.slice(pre + stLen, size)) == tpl);\n", "    function tplState(int idx, int pre, int stLen, int suf, byte[32] tpl) : byte[] {\n        int size = pre + stLen + suf;\n        int base = OpTxInputScriptSigLen(idx) - size;\n        byte[] rs = OpTxInputScriptSigSubstr(idx, base, base + size);\n        require(tx.inputs[idx].scriptPubKey == byte[](new ScriptPubKeyP2SHFromRedeemScript(rs)));\n")] },
  { id: "AU-KIA-S0", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIAS0"] }, note: "noStrays scan slot 0: a stray of the entry at token slot 0 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x0, e0, e0 + 32)) != me);", 'require(true);')] },
  { id: "AU-KIA-S1", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIAS1"] }, note: "noStrays scan slot 1: a stray of the entry at token slot 1 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x1, e1, e1 + 32)) != me);", 'require(true);')] },
  { id: "AU-KIA-S2", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIAS2"] }, note: "noStrays scan slot 2: a stray of the entry at token slot 2 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x2, e2, e2 + 32)) != me);", 'require(true);')] },
  { id: "AU-KIA-S3", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIAS3"] }, note: "noStrays scan slot 3: a stray of the entry at token slot 3 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x3, e3, e3 + 32)) != me);", 'require(true);')] },
  { id: "AU-KIA-5", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIA03"] }, note: "settle: the entry is the only input of its covenant id (a sibling UTXO of the id beside the fill)", edits: [rep("        int n = int(nb);\n        int self = this.activeInputIndex;\n        byte[32] selfId = OpInputCovenantId(self);\n        require(OpCovInputCount(selfId) == 1);\n", "        int n = int(nb);\n        int self = this.activeInputIndex;\n        byte[32] selfId = OpInputCovenantId(self);\n")] },
  { id: "AU-KIA-6", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIA04"] }, note: "the custody carries the token covenant id (not a UTXO of another token of the same program owned by the entry)", edits: [del("        require(OpInputCovenantId(tokenIn) == tokenCovId);\n")] },
  { id: "AU-KIA-7", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIA05"] }, note: "the custody is owned by this entry's covenant id (not tokens of another id: the entry's real custody would be orphaned)", edits: [del("            require(byte[32](tin.slice(1, 33)) == selfId);\n")] },
  { id: "AU-KIA-8", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIA06"] }, note: "the custody has id_type 2 (covenant id): owner bytes equal to the id under id_type 3 are not the custody", edits: [del("            require(tin.slice(33, 36) == byte[](0x010208));\n")] },
  { id: "AU-KIA-9", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIA07"] }, note: "the custody is not a minter (is_minter 0)", edits: [del("            require(tin.slice(44, 46) == byte[](0x0100));\n")] },
  { id: "AU-KIA-10", file: "KobIfdAskKron", run: { [T_NEG]: ["KI-R6","KI-R7"] }, note: "refund only once due: min(expiryDaa, 90 days idle)", edits: [del("            require(tx.daa >= idleEnd);\n")] },
  { id: "AU-KIA-11", file: "KobIfdAskKron", run: { [T_NEG]: ["KI-R8"] }, note: "refund: the maker gets the carriers minus at most refundTip", edits: [del("            require(tx.outputs[self].value + refundTip >= carriers);\n")] },
  { id: "AU-KIA-12", file: "KobIfdAskKron", hold: { [T_AU_IA]: ["NAU-KIA34"] }, note: "merge: scale > 0 (the merge needs the exit at k to quote at this scale, and KobCondBidKron.settle refuses scale <= 0: NAU-KIA34 stays refused at the exit; AU-KIA-12x removes both)", edits: [rep("                // input k\n                require(scale > 0);\n", "                // input k\n")] },
  { id: "AU-KIA-12x", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIA34"] }, note: "the entry's merge scale > 0 and the exit's scale > 0 removed together: a merge at scale -1000 leaves the entry 1.5 KAS below its value", edits: [rep("                // input k\n                require(scale > 0);\n", "                // input k\n")], also: [{ file: "KobCondBidKron", edits: [rep("        require(n >= minFill || n == amountLeft);\n        require(scale > 0);\n", "        require(n >= minFill || n == amountLeft);\n")] }] },
  { id: "AU-KIA-13", file: "KobIfdAskKron", hold: { [T_AU_IA]: ["NAU-KIA33"] }, note: "merge: m > 0 (the exit at k must settle n = m, and KobCondBidKron.settle refuses n = 0: NAU-KIA33 stays refused at the exit; AU-KCB-5x removes both)", edits: [del("                require(m > 0);\n")] },
  { id: "AU-KIA-14", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIA08"] }, note: "merge: the exit terms [198..253) (slipBps .. minRestDaa) are the committed exitState", edits: [del("                require(x.slice(198, 253) == st.slice(198, 253));\n")] },
  { id: "AU-KIA-15", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIA09"] }, note: "merge: the exit's armed push opcode (state [261]) is the committed one (a re-encoded exit is another script)", edits: [del("                require(x.slice(261, 262) == st.slice(261, 262));\n")] },
  { id: "AU-KIA-16", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIA10"] }, note: "merge: the exit terms [270..288) (bandDaa, keeperTip) are the committed exitState", edits: [del("                require(x.slice(270, 288) == st.slice(270, 288));\n")] },
  { id: "AU-KIA-17", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIA11"] }, note: "fill: not before activeFrom", edits: [del("                require(tx.daa >= activeFrom);\n")] },
  { id: "AU-KIA-18", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIA12"] }, note: "fill: scale > 0 (hostile field: at a negative scale the proceeds are negative)", edits: [rep("                require(tx.daa >= activeFrom);\n                require(scale > 0);\n", "                require(tx.daa >= activeFrom);\n")] },
  { id: "AU-KIA-19", file: "KobIfdAskKron", run: { [T_NEG]: ["NI12"] }, note: "fill: tip >= 0 (hostile field)", edits: [del("                require(tip >= 0);\n")] },
  { id: "AU-KIA-20", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIA13"] }, note: "fill: prefund >= 0 (hostile field: the exit would hold less than the proceeds)", edits: [del("                require(prefund >= 0);\n")] },
  { id: "AU-KIA-21", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIA14"] }, note: "fill: exitCarrier >= 0 (hostile field)", edits: [del("                require(exitCarrier >= 0);\n")] },
  { id: "AU-KIA-22", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIA15"] }, note: "fill: n <= amountLeft (the exit would record more than the entry sold)", edits: [del("                require(n <= amountLeft);\n")] },
  { id: "AU-KIA-23", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIA16"] }, note: "entry auction: tx.daa >= t (CLTV proves the time; a later t is a lower sell price)", edits: [del("                            require(tx.daa >= t);\n")] },
  { id: "AU-KIA-24", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIA17"] }, note: "entry auction: t >= origin (a time before the origin is refused; it could only raise the price)", edits: [del("                            require(t >= newArmed);\n")] },
  { id: "AU-KIA-25", file: "KobIfdAskKron", run: { [T_RPT]: ["NRPB6b"] }, note: "repeat: while a minimum fill of re-arms is left, a fill takes at most that many (and is booked)", edits: [del("                    require(rptAmount <= 1 || rptAmount - 1 < minFill);\n")] },
  { id: "AU-KIA-26", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIA18"] }, note: "the exit's template is KobCondBidKron (COND_BID_TPL; cPre / cSuf of an attacker template build an anyone-can-spend exit)", edits: [del("                require(blake3(byte[](cPre.length as byte[8]) + cPre + byte[](cSuf.length as byte[8]) + cSuf) == COND_BID_TPL);\n")] },
  { id: "AU-KIA-27", file: "KobIfdAskKron", run: { [T_NEG]: ["KI-A10"] }, note: "rest: the remainder custody keeps its carrier", edits: [del("                        require(tx.outputs[tokOut].value >= tx.inputs[tokenIn].value);\n")] },
  { id: "AU-KIA-28", file: "KobIfdAskKron", run: { [T_NEG]: ["NI7"] }, note: "sold out: the last exit gets the proceeds plus both carriers", edits: [del("                    require(tx.outputs[exitOut].value >= proceeds + carriers);\n")] },
  { id: "AU-KIA-29", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIA19"] }, note: "continuation: exactly one output bound to the entry's id", edits: [del("            require(OpCovOutputCount(selfId) == 1);\n")] },
  { id: "AU-KIA-30", file: "KobIfdAskKron", run: { [T_NEG]: ["NI8"], [T_RPT]: ["NRPB8","NRPB15","NRPB16"] }, note: "continuation: the entry keeps its floor (fill, sold-out repeating, merge)", edits: [del("            require(tx.outputs[c].value >= floor);\n")] },
  { id: "AU-KIA-31", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIA20"] }, note: "termination: no output bound to the entry's id", edits: [del("            require(OpCovOutputCount(selfId) == 0);\n")] },
  { id: "AU-KIA-32", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIA21"] }, note: "close: the entry is the only input of its covenant id", edits: [rep("        require(tx.daa >= idleEnd);\n        byte[32] selfId = OpInputCovenantId(self);\n        require(OpCovInputCount(selfId) == 1);\n", "        require(tx.daa >= idleEnd);\n        byte[32] selfId = OpInputCovenantId(self);\n")] },
  { id: "AU-KIA-33", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIA22"] }, note: "close: no output bound to the entry's id", edits: [rep("        require(OpCovInputCount(tokenCovId) == 0);\n        require(OpCovOutputCount(selfId) == 0);\n", "        require(OpCovInputCount(tokenCovId) == 0);\n")] },
  { id: "AU-KIA-34", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIA23"] }, note: "close: output i pays P2PK(maker)", edits: [del("        require(tx.outputs[self].scriptPubKey == byte[](new ScriptPubKeyP2PK(maker)));\n")] },
  { id: "AU-KIA-35", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIA24"] }, note: "close: the maker gets the carrier minus at most refundTip", edits: [del("        require(tx.outputs[self].value + refundTip >= tx.inputs[self].value);\n")] },
  { id: "AU-KIA-36", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIA25"] }, note: "update: the entry is the only input of its covenant id", edits: [rep("    entry update(int ev, int tk) {\n        // Row 1: native lane only (KIP-21 user lanes are refused), for every entry.\n        require(OpTxSubnetId() == byte[20](byte[](0 as byte[8]) + byte[](0 as byte[8]) + byte[](0 as byte[4])));\n        int self = this.activeInputIndex;\n        byte[32] selfId = OpInputCovenantId(self);\n        require(OpCovInputCount(selfId) == 1);\n", "    entry update(int ev, int tk) {\n        // Row 1: native lane only (KIP-21 user lanes are refused), for every entry.\n        require(OpTxSubnetId() == byte[20](byte[](0 as byte[8]) + byte[](0 as byte[8]) + byte[](0 as byte[4])));\n        int self = this.activeInputIndex;\n        byte[32] selfId = OpInputCovenantId(self);\n")] },
  { id: "AU-KIA-37", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIA26"] }, note: "update: only a stop entry arms (entryStop > 0)", edits: [del("        require(entryStop > 0);\n")] },
  { id: "AU-KIA-38", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIA27"] }, note: "update: only while unarmed (an armed entry would pay keeperTip again, an auction would restart)", edits: [del("        require(armed == 0);\n")] },
  { id: "AU-KIA-39", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIA28"] }, note: "update: keeperTip >= 0 (hostile field)", edits: [del("        require(keeperTip >= 0);\n")] },
  { id: "AU-KIA-40", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIA29"] }, note: "update: no arm before activeFrom", edits: [rep("        require(keeperTip >= 0);\n        require(tx.daa >= activeFrom);\n", "        require(keeperTip >= 0);\n")] },
  { id: "AU-KIA-41", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIA30"] }, note: "update: exactly one output bound to the entry's id", edits: [rep("        require(touchAsk(ev, tk) <= entryStop);\n        require(OpCovOutputCount(selfId) == 1);\n", "        require(touchAsk(ev, tk) <= entryStop);\n")] },
  { id: "AU-KIA-42", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIA31"] }, note: "update: the continuation is this script with armed = 1 (no other field changed)", edits: [del("        require(tx.outputs[c].scriptPubKey == contSpk(1, amountLeft, rptAmount));\n")] },
  { id: "AU-KIA-43", file: "KobIfdAskKron", run: { [T_NEG]: ["KI-C1"] }, note: "cancel: SIGHASH_ALL only", edits: [del("        require(sb[64] == SIGHASH_ALL);\n")] },
  { id: "AU-KIA-44", file: "KobIfdAskKron", run: { [T_NEG]: ["KI-C2"] }, note: "cancel: the maker's signature", edits: [del("        require(checkSig(s, maker));\n")] },
  { id: "AU-KIA-45", file: "KobIfdAskKron", run: { [T_AU_IA]: ["NAU-KIA35"] }, inputOnly: ["NAU-KIA35"], note: "booking: n < MERGE_K (2^53), so the merge argument -(k * 2^53 + n) does not overflow into k; the KRON program refuses a custody above its amount cap on its own input, so only the entry flips (as V3-C-mergek in kron-sell)", edits: [del("                    require(n < MERGE_K);\n")] },
  // ---- KobCondBidKron: the refund of a terminal non-re-arm fill
  // The entries are BR-*. The witnesses are NBR* in kron_v2_buy_bid_refund.
  { id: "BR-1", file: "KobCondBidKron", run: { [T_BR]: ["NBR14"] }, note: "refundTo aliasing guard: the input at the refund slot is a token input or a plain key input, not another order (a KobAskKron of the same maker whose payout doubles as the refund)", edits: [rep("            require(ci == tokenCovId || ci == ZERO32);\n", "            require(true);\n")] },
  { id: "BR-2", file: "KobCondBidKron", run: { [T_BR]: ["NBR01", "NBR02"] }, note: "refundTo: the named output pays P2PK(maker) (another key, a non-P2PK script)", edits: [del("        require(tx.outputs[r].scriptPubKey == byte[](new ScriptPubKeyP2PK(maker)));\n")] },
  { id: "BR-3", file: "KobCondBidKron", run: { [T_BR]: ["NBR03", "BRKC63"] }, note: "refundTo: the refund carries at least rem (256 sompi short, with the right tag)", edits: [del("        require(tx.outputs[r].value >= rem);\n")] },
  { id: "BR-3t", file: "KobCondBidKron", run: { [T_BR]: ["BRKC60", "BRKC62"] }, note: "refundTo: the value is the input index modulo REFUND_TAG: without it two bids of one maker share one output", edits: [del("        require(tx.outputs[r].value % REFUND_TAG == self);\n")] },
  { id: "BR-4", file: "KobCondBidKron", run: { [T_BR]: ["NBR01", "NBR02", "NBR03", "NBR04", "NBR09", "NBR11", "NBR12", "NBR14", "BRKC60", "BRKC62", "BRKC64"] }, note: "terminal fill: refundTo is called at all (every refund-layout attack that keeps the delivery at deliveryCarrier or more is accepted)", edits: [del("                    refundTo(self, refundOut, rem);\n")] },
  { id: "BR-5", file: "KobCondBidKron", run: { [T_BR]: ["NBR05"] }, note: "terminal fill with a refund: the delivery keeps deliveryCarrier (256 sompi below it, refund 256 sompi above rem)", edits: [del("                    require(tx.outputs[self].value >= deliveryCarrier);\n")] },
  { id: "BR-7", file: "KobCondBidKron", run: { [T_BR]: ["NBR04"] }, note: "the refund branch is entered only by the condition: if (false) always takes the delivery-only branch, so a missing refund at rem 6 KAS is accepted", edits: [rep("                if (rem >= REFUND_MIN) {", "                if (false) {")] },
  { id: "BR-8", file: "KobCondBidKron", run: { [T_BR]: ["NBR06"] }, note: "threshold boundary: rem >= REFUND_MIN becomes rem > REFUND_MIN, so rem exactly REFUND_MIN may stay on the delivery", edits: [rep("                if (rem >= REFUND_MIN) {", "                if (rem > REFUND_MIN) {")] },
  { id: "BR-9", file: "KobCondBidKron", run: { [T_BR]: ["NBR07"] }, note: "threshold boundary: rem >= REFUND_MIN - 1, so rem = REFUND_MIN - 1 may be split off a delivery that keeps only deliveryCarrier", edits: [rep("                if (rem >= REFUND_MIN) {", "                if (rem >= REFUND_MIN - 1) {")] },
];
