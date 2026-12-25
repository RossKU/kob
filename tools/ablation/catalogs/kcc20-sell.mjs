// KCC-20 sell-first suite (amounts in base units, prices per whole token): contracts/orders.
//
// Scenario ids follow the test names (NRP* / NRPB*).
//
// Touch trigger: the T*-* entries. lib/touch.mjs generates one per evidence check (see README).
//
// Base-unit checks (minFill, quoteOf rounding, price >= tip, the repeat merge pushes): the V-*
// entries, flipped by the V3* scenarios of the v3_* test fns.
//
// Every `require` of KobAsk, KobBid, KobCondAsk and KobIfdBid is an entry below (expect or hold) or
// one of the checks listed here. The AU-* entries and the scenarios NAU-* of the v3_audit_* test
// fns cover what the other entries leave open.
//
// The unrolled stray scans have one entry per slot line (AU-A-S<k>, AU-B-S<k>, AU-IB-S<k>, and
// AU-CA-S<k> likewise). Each is a stray of the order at token slot k on the 8/8 token. The scan
// bounds have one input-only entry each: a 9th token input. The KCC-20 program refuses it on its
// own input, so only the order flips.
//
// Planted inputs (NAU-A03 / A04, CA03 / CA04, B13, IB13) are UTXOs that carry the token covenant id
// and that no token program created. They follow the pair suite's NP25 / NP26. Consensus cannot
// produce them and the orders refuse them anyway.
//
// Defence in depth (hold + combined):
// - fill n > 0 and the minFill rule (AU-A-13 / 13x, AU-CA-15 / 15x);
// - the IFD exit script equality and its genesis id, the covenant id being derived from the script
//   (AU-IB-20 / 20x);
// - the exit template hash. It holds NI4 (also refused by the script equality) and flips NAU-IB34,
//   a look-alike exit template.
//
// Checks without a witness attack (not in the catalog):
// - Cancel `require(sb.length == 65)` (KobAsk, KobBid, KobCondAsk, KobIfdBid). `sb[64]` of a
//   shorter signature fails on its own, and a longer one is no Schnorr signature for checkSig.
// - Refund `require(refundTip >= 0)` (KobAsk, KobBid, KobCondAsk, KobIfdBid). Its only use is
//   `tx.outputs[self].value + refundTip >= <carriers / escrow>`. A negative refundTip only raises
//   what the maker must receive, so no transaction becomes acceptable when the check is removed.
// - KobCondAsk update `require(side == SIDE_BID)`. touch() returns SIDE_ASK or SIDE_BID only
//   (SIDE_BID unless tk >= 0), so the else branch of `side == SIDE_ASK` always has
//   side == SIDE_BID.
// - KobBid delivery modes (DM-* entries; docs/design/bid-delivery-spec.md). These have no attack of
//   their own:
//   - `require(topupTip >= 0)`. A negative tip only makes the filler add KAS to the escrow.
//   - `require(have >= 0)`. A negative amount would only shrink the maker's receive UTXO before
//     the gain. The token program keeps amounts non-negative.
//   - isCustody's P2SH line. A planted non-P2SH look-alike custody, which consensus cannot
//     produce, could only add tokens to the order. The real custody is then a stray and every
//     other UTXO of the id is refused.
//   - `require(rem + onDelivery >= 0)`. Given reserve >= 0, rem >= -released, and with onDelivery
//     0 the token program keeps the continued UTXO's KAS. With a negative reserve it is the second
//     check of AU-B-7 / AU-B-7x.
//   - In the top-up branch, `total = have + n`, `haveKas = ...`, `onDelivery = 0` and
//     `mid = rst.slice(42, 79)`. The token program's borrow path pins the successor's state, gain
//     and KAS. Removing them only makes honest top-ups fail.
//   - `onDelivery = 0` of the custody branch and the noStrays exclusion `x_k != custody`.
//     Removing them only refuses honest fills.
//   - BOUGHT_AT. A wrong window breaks every honest continuation. The window is asserted by
//     modes_budgets_and_layout.
// - The KobBid refundTo aliasing guard. The BR-B-* entries below flip its
//   `require(ci == tokenCovId || ci == ZERO32)` as a whole (scenarios BR37 / BR38). Its two halves
//   and the `if (r < tx.inputs.length)` condition have no attack of their own. Dropping either
//   half of the disjunction, or reading OpInputCovenantId(r) at r >= N where the script fails,
//   only makes honest fills fail. The positive controls pin that: BR11+ (slot at a token input),
//   BR12+ (plain funding input) and BR13+ (the ask's custody token input). No transaction becomes
//   acceptable.
import { del, rep, rx, rxDel } from '../lib/edits.mjs';
import { touchMutations } from '../lib/touch.mjs';
import { withPublicMint } from '../lib/pm.mjs';

export const suite = {
  name: 'kcc20-sell',
  family: 'KCC-20 v2',
  testBin: 'kob_v2_tests',
  srcDir: 'contracts/orders',
  templateMarker: null,
  expectedTemplates: 1,
};

const T_RPT = 'v2_repeat_ifd_attacks';
// The evidence of another extension commitment, in the audit_pair_sec_tests binary (the KAS-quoted
// stops on the 8/8, 3/3 and public-mint programs).
const T_AUD = 'audit_pair_sec_tests::aud_ext_kas_stops_refuse_evidence_of_another_extension_commitment';
// Touch trigger batteries, one test fn per trigger kind.
const T_SET = 'v2_touch_cond_settle';
const T_ARM = 'v2_touch_cond_arm';
const T_TRL = 'v2_touch_cond_trail';
const T_IF = 'v2_touch_ifd_fill';
const T_IA = 'v2_touch_ifd_arm';
// Every touch battery runs on the 8/8 program (the test fns above) and on the reference 3/3
// program (the same fn with _3x3). on3x3 adds the 3/3 twin of every battery run of a
// touchMutations spec. It leaves out the scenarios whose shape the 3/3 program refuses (SKIPPED in
// its output: NTA16 needs 3 token inputs and 4 token outputs).
const BATTERIES = new Set([T_SET, T_ARM, T_TRL, T_IF, T_IA]);
const NOT_ON_3x3 = new Set(['NTA16']);
function with3x3(run) {
  const out = { ...run };
  for (const [t, ids] of Object.entries(run)) {
    const k = BATTERIES.has(t) ? ids.filter(id => !NOT_ON_3x3.has(id)) : [];
    if (k.length) out[`${t}_3x3`] = k;
  }
  return out;
}
function on3x3(runs) {
  return Object.fromEntries(
    Object.entries(runs).map(([check, r]) => [
      check,
      r.run || r.hold ? { ...r, ...(r.run && { run: with3x3(r.run) }), ...(r.hold && { hold: with3x3(r.hold) }) } : with3x3(r),
    ]),
  );
}
const T_TM = 'v2_negative_trigger_manipulation';
const T_LC = 'v2_lifecycle_stop_auction_keeper_trailing';
const T_STRAY = 'v2_lifecycle_stray_custody';
const T_IFD = 'v2_lifecycle_ifd_stop_entry';
// Test fns for the base-unit checks.
const T_MIN = 'v3_min_fill';
const T_RND = 'v3_rounding';
const T_TIP = 'v3_tip';
const T_FOK = 'v3_fok';
const T_MRG = 'v3_merge_push';
// Test fns for every require of the four templates.
const T_AK = 'v2_lifecycle_auctions_and_kill';
const T_TCE = 'v2_negative_tif_cancel_expiry';
const T_LIM = 'v2_negative_limits_and_tips';
const T_TV = 'v2_negative_time_variants';
const T_AU_A = 'v3_audit_ask';
const T_AU_B = 'v3_audit_bid';
const T_AU_CA = 'v3_audit_cond_ask';
const T_AU_CAS = 'v3_audit_cond_ask_strays';
const T_AU_IB = 'v3_audit_ifd_bid';
const T_OI = 'v2_negative_oco_and_ifd';
// A terminal fill of the bid returns the KAS beyond deliveryCarrier to the maker (BR scenarios).
const T_BR = 'v3_bid_refund';
// KobBid delivery modes (docs/design/bid-delivery-spec.md): the kob_bid_modes_tests binary (DM-*
// entries, and the KobBid entries above whose check also guards a mode-1 / mode-2 shape).
const M_NEG = 'kob_bid_modes_tests::modes_fill_negatives';
const M_STRAY = 'kob_bid_modes_tests::modes_stray_guard';
const M_SLOTS = 'kob_bid_modes_tests::modes_stray_guard_slots_8x8';
const M_END = 'kob_bid_modes_tests::modes_refund_cancel_claim';
const M_ORD = 'kob_bid_modes_tests::modes_ordering_and_slots';

export const mutations = withPublicMint([
  // ---- KobCondAsk
  {
    id: 'A1',
    file: 'KobCondAsk',
    test: T_RPT,
    expect: ['NRP10'],
    note: 'TP without the entry only from rptUntil',
    edits: [
      del('                        require(tx.daa >= rptUntil);'),
    ],
  },
  {
    id: 'A2',
    file: 'KobCondAsk',
    test: T_RPT,
    expect: ['NRP13'],
    note: 'stop leg refuses the entry (present == 0)',
    edits: [
      del('                    require(present == 0);'),
    ],
  },
  {
    id: 'A3',
    file: 'KobCondAsk',
    run: { [T_RPT]: ['NRP14'] },
    hold: { [T_RPT]: ['NRP28'], [T_MRG]: ['V3CA07'] },
    note: "entry's merge argument = -(own index * 2^53 + n) (NRP28: the entry's arming update starts with a minimal index push and is also refused by the 0x08 first-byte check, see V-CA-08x; V3CA07: an 8-byte negative ev in the entry's update is refused by the entry itself)",
    edits: [
      del('                require(int(byte[8](OpTxInputScriptSigSubstr(pin, 1, 9))) == 0 - (self * MERGE_K + n));'),
    ],
  },
  {
    id: 'A4',
    file: 'KobCondAsk',
    test: T_RPT,
    expect: ['NRP11'],
    note: 'maker payout floor (partial re-arming TP: maker >= proceeds - budget)',
    edits: [
      rep(`                require(tx.outputs[self].value >= allIn);
                outOwner = selfId;`, '                outOwner = selfId;'),
    ],
  },
  {
    id: 'A5',
    file: 'KobCondAsk',
    run: { [T_RPT]: ['NRP12'], [T_RND]: ['V3CA04'] },
    note: 'sell-out: entry gets the budget and the exit carriers',
    edits: [
      del('                    require(tx.outputs[OpCovOutputIdx(parent, 0)].value >= tx.inputs[pin].value + rptBudget + carriers);'),
    ],
  },
  { id: "AU-CA-44", file: "KobCondAsk", run: { [T_AU_CAS]: ["NAU-CA39"] }, inputOnly: ["NAU-CA39"], note: "noStrays bound: at most MAX_TOK_IN = 8 token inputs (a 9th is not scanned; the KCC-20 program refuses a 9th input on its own, so only the order flips)", edits: [del("        require(cnt <= MAX_TOK_IN);\n")] },
  { id: "AU-CA-S0", file: "KobCondAsk", run: { [T_AU_CAS]: ["NAU-CAS0"] }, note: "noStrays scan slot 0: a stray of the conditional at token slot 0 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x0, e0, e0 + 32)) != me);", 'require(true);')] },
  { id: "AU-CA-S1", file: "KobCondAsk", run: { [T_AU_CAS]: ["NAU-CAS1"] }, note: "noStrays scan slot 1: a stray of the conditional at token slot 1 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x1, e1, e1 + 32)) != me);", 'require(true);')] },
  { id: "AU-CA-S2", file: "KobCondAsk", run: { [T_AU_CAS]: ["NAU-CAS2"] }, note: "noStrays scan slot 2: a stray of the conditional at token slot 2 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x2, e2, e2 + 32)) != me);", 'require(true);')] },
  { id: "AU-CA-S3", file: "KobCondAsk", run: { [T_AU_CAS]: ["NAU-CAS3"] }, note: "noStrays scan slot 3: a stray of the conditional at token slot 3 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x3, e3, e3 + 32)) != me);", 'require(true);')] },
  { id: "AU-CA-S4", file: "KobCondAsk", run: { [T_AU_CAS]: ["NAU-CAS4"] }, note: "noStrays scan slot 4: a stray of the conditional at token slot 4 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x4, e4, e4 + 32)) != me);", 'require(true);')] },
  { id: "AU-CA-S5", file: "KobCondAsk", run: { [T_AU_CAS]: ["NAU-CAS5"] }, note: "noStrays scan slot 5: a stray of the conditional at token slot 5 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x5, e5, e5 + 32)) != me);", 'require(true);')] },
  { id: "AU-CA-S6", file: "KobCondAsk", run: { [T_AU_CAS]: ["NAU-CAS6"] }, note: "noStrays scan slot 6: a stray of the conditional at token slot 6 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x6, e6, e6 + 32)) != me);", 'require(true);')] },
  { id: "AU-CA-S7", file: "KobCondAsk", run: { [T_AU_CAS]: ["NAU-CAS7"] }, note: "noStrays scan slot 7: a stray of the conditional at token slot 7 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x7, e7, e7 + 32)) != me);", 'require(true);')] },
  // ---- KobIfdBid
  {
    id: 'B1',
    file: 'KobIfdBid',
    test: T_RPT,
    hold: { [T_RPT]: ['NRP21'] },
    note: 'exit is a genuine KobCondAsk (template + P2SH check) (the crafted input also fails the exit-terms comparison, confirmed on its own by FXL3a/b, so removing the template check alone holds)',
    edits: [
      rep('            byte[] x = tplState(k, COND_PRE, EXIT_STATE_LEN, COND_SUF, COND_TPL);', '            byte[] x = OpTxInputScriptSigSubstr(k, OpTxInputScriptSigLen(k) - EXIT_STATE_LEN - COND_SUF, OpTxInputScriptSigLen(k) - COND_SUF);'),
    ],
  },
  {
    id: 'B2',
    file: 'KobIfdBid',
    test: T_RPT,
    hold: { [T_RPT]: ['NRP20'] },
    note: "exit's parent = this entry (the parent check is part of the exit-tail comparison with rptPrice; a plain exit also fails on rptPrice, so removing the parent alone holds)",
    edits: [
      rep('byte[](0x20) + byte[](selfId) + byte[](0x08)', 'byte[](0x20) + x.slice(280, 312) + byte[](0x08)'),
    ],
  },
  {
    id: 'B3',
    file: 'KobIfdBid',
    run: { [T_MRG]: ['V3IB07'] },
    hold: { [T_RPT]: ['NRP22'] },
    note: "exit sells exactly m (its sigscript n; V3IB07: the exit refunds, n = 0) (NRP22: the exit's update starts with a minimal index push, refused by the 0x08 first-byte check)",
    edits: [
      del('            require(int(byte[8](OpTxInputScriptSigSubstr(k, 1, 9))) == m);'),
    ],
  },
  {
    id: 'B4',
    file: 'KobIfdBid',
    test: T_RPT,
    expect: ['NRP23'],
    note: 'm > 0',
    edits: [
      del('            require(m > 0);'),
    ],
  },
  {
    id: 'B5',
    file: 'KobIfdBid',
    test: T_RPT,
    expect: ['NRP17'],
    note: 'continuation SPK equality (fill/merge)',
    edits: [
      del('            require(tx.outputs[c].scriptPubKey == contSpk(newLeft, newArmed, newRpt));'),
    ],
  },
  {
    id: 'B5b',
    file: 'KobIfdBid',
    test: T_RPT,
    expect: ['NRP18'],
    note: 'empty stop entry re-arms unarmed',
    edits: [
      rep(`if (amountLeft == 0) {
                newArmed = 0;
`, `if (amountLeft == 0) {
`),
    ],
  },
  {
    id: 'B6',
    file: 'KobIfdBid',
    test: T_RPT,
    expect: ['NRP15'],
    note: 'merge floor (the budget of m)',
    edits: [
      del('            floor = tx.inputs[self].value + quoteOf(m, rate, scale - 1);'),
    ],
  },
  {
    id: 'B7',
    file: 'KobIfdBid',
    test: T_RPT,
    expect: ['NRP24'],
    note: 'stray scan in merge (shares the fill guard)',
    edits: [
      rep(`        noStrays(selfId);
        require(scale > 0);`, '        require(scale > 0);'),
    ],
  },
  {
    id: 'B8',
    file: 'KobIfdBid',
    test: T_RPT,
    expect: ['NRP6'],
    note: "booking: the exit's rptUntil counts from the entry UTXO's DAA (its last activity), never from the filler's t (the cycle dated by t instead)",
    edits: [
      rep(`                int idleEnd = OpTxInputDaaScore(self) + MAX_IDLE;
                xUntil`, `                int idleEnd = t + MAX_IDLE;
                xUntil`),
    ],
  },
  {
    id: 'B9',
    file: 'KobIfdBid',
    test: T_RPT,
    expect: ['NRP7'],
    note: 'repeating entry never terminates on a fill',
    edits: [
      rep('            if (newLeft > 0 || rptAmount > 0) {', '            if (newLeft > 0) {'),
    ],
  },
  // ---- mutation controls (from mutate.sh, KCC-20 auction / keeperTip checks)
  {
    id: 'M2',
    file: 'KobCondAsk',
    test: T_LC,
    expect: ['NA3'],
    note: 'control: stop auction time >= arming origin (require(t >= newArmed))',
    edits: [del('require(t >= newArmed);')],
  },
  {
    id: 'M4',
    file: 'KobCondAsk',
    test: T_LC,
    expect: ['NK2'],
    note: 'control: keeperTip >= 0 on update',
    edits: [del('require(keeperTip >= 0);')],
  },
  {
    id: 'FXE1',
    file: 'KobAsk',
    test: 'v2_fix_pass_regressions',
    expect: ['FXE1', 'FXE2'],
    note: 'the IOC return is positional (tokOut == tokenIn): no shared remainder, no remainder that is also a bid delivery',
    edits: [del('                    require(tokOut == tokenIn);\n')],
  },
  {
    id: 'FXL3a',
    file: 'KobIfdBid',
    test: T_RPT,
    expect: ['NRP25', 'NRP27'],
    note: 'the merge requires the exit terms [0..181) (maker, legs) to be the committed exitState',
    edits: [del('            require(x.slice(0, 181) == st.slice(0, 181));\n')],
  },
  {
    id: 'FXL3b',
    file: 'KobIfdBid',
    test: T_RPT,
    expect: ['NRP26'],
    note: 'the merge requires parent = this entry and rptPrice = its budget rate (price + tip)',
    edits: [rxDel('int rate = price + tip;', /^\s*require\(x\.slice\(279, 322\) == [^\n]*\);$/m)],
  },
  {
    id: 'V-IB-scale',
    file: 'KobIfdBid',
    test: T_RPT,
    expect: ['NRP30'],
    note: "merge: the committed exit (exitState, compared with the exit's state) quotes at the entry's scale (else the exit returns budget(m) at its scale and the entry re-arms m at its own)",
    edits: [del('            require(int(byte[8](st.slice(118, 126))) == scale);\n')],
  },
  // ---- touch trigger: KobCondAsk touchAsk (stop leg armed inside its fill) and touch
  // (update: arm / trail)
  ...touchMutations({
    prefix: 'TA',
    file: 'KobCondAsk',
    fn: 'function touchAsk(int ev, int tk) : int {',
    what: 'touchAsk (settle, stop leg)',
    runs: on3x3({
      push08: { [T_SET]: ['NTA10'] },
      npos: { [T_SET]: ['NTA11'] },
      tpl: { [T_SET]: ['NTA17'] },
      p2sh: { [T_SET]: ['NTA18'] },
      token: { [T_SET]: ['NTA07b'] },
      scale: { [T_SET]: ['NTA08'] },
      mintouch: { [T_SET]: ['NTA09'] },
      slope: { [T_SET]: ['NTA05'] },
      cltv: { [T_SET]: ['NTA01', 'NTA02', 'NTA03', 'NTA04'] },
      interval: { [T_SET]: ['NTA04'] },
      ivpos: { [T_SET]: ['NTA04n2', 'NTA04n3'] },
      active: { [T_SET]: ['NTA03'] },
      tokdaa: { [T_SET]: ['NTA02'] },
      tkcov: { [T_SET]: ['NTA02b'] },
      owner: { [T_SET]: ['NTA15', 'NTA16'] },
      // The evidence ask's stray guard and the token program also refuse the look-alike holder /
      // non-P2SH input.
      tktpl: { run: { [T_SET]: ['NTA02c'] }, inputOnly: ['NTA02c'] },
      tkp2sh: { run: { [T_SET]: ['NTA02d'] }, inputOnly: ['NTA02d'] },
      // Only the evidence ask and its custody trade the other commitment (the token program
      // refuses the mix).
      ext: { run: { [T_AUD]: ['NAUD-EXT-CA3'] }, inputOnly: ['NAUD-EXT-CA3'] },
    }),
  }),
  {
    id: 'TA-rule',
    file: 'KobCondAsk',
    run: { [T_SET]: ['NTA19'], [T_TM]: ['NT3'] },
    note: 'settle, unarmed stop leg: the evidence ask quotes <= stopPrice',
    edits: [rxDel('    entry settle(', /^\s*require\(rp <= stopPrice\);$/m)],
  },
  ...touchMutations({
    prefix: 'TU',
    file: 'KobCondAsk',
    fn: 'function touch(int ev, int tk) : (int, int) {',
    what: 'touch (update: arm on an ask, trail on a bid)',
    runs: on3x3({
      push08: { [T_ARM]: ['NTU10'], [T_TRL]: ['NTT10', 'NTT11'] },
      npos: { [T_ARM]: ['NTU11'] },
      tpl: { [T_ARM]: ['NTU17'], [T_TRL]: ['NTT17'] },
      p2sh: { [T_ARM]: ['NTU18'], [T_TRL]: ['NTT18'] },
      token: { [T_ARM]: ['NTU07b'], [T_TRL]: ['NTT07'] },
      scale: { [T_ARM]: ['NTU08'], [T_TRL]: ['NTT08'] },
      mintouch: { [T_ARM]: ['NTU09'], [T_TRL]: ['NTT09'] },
      slope: { [T_ARM]: ['NTU05'], [T_TRL]: ['NTT05'] },
      cltv: { [T_ARM]: ['NTU01', 'NTU02', 'NTU03', 'NTU04'], [T_TRL]: ['NTT01', 'NTT03', 'NTT04'] },
      interval: { [T_ARM]: ['NTU04'], [T_TRL]: ['NTT04'] },
      ivpos: { [T_ARM]: ['NTU04n2', 'NTU04n3'], [T_TRL]: ['NTT04n2', 'NTT04n3'] },
      active: { [T_ARM]: ['NTU03'], [T_TRL]: ['NTT03'] },
      tokdaa: { [T_ARM]: ['NTU02'] },
      tkcov: { [T_ARM]: ['NTU02b'] },
      owner: { [T_ARM]: ['NTU15', 'NTU16'] },
      tktpl: { run: { [T_ARM]: ['NTU02c'] }, inputOnly: ['NTU02c'] },
      tkp2sh: { run: { [T_ARM]: ['NTU02d'] }, inputOnly: ['NTU02d'] },
      // An update next to fills of units of another commitment. Every input accepts it without
      // the check.
      ext: { [T_AUD]: ['NAUD-EXT-CA1'] },
      bidext: { [T_AUD]: ['NAUD-EXT-CA2'] },
    }),
  }),
  {
    id: 'TU-rule',
    file: 'KobCondAsk',
    test: T_ARM,
    expect: ['NTU19'],
    note: 'update, arm: the evidence ask quotes <= stopPrice',
    edits: [rxDel('    entry update(int ev, int tk) {', /^\s*require\(rp <= stopPrice\);$/m)],
  },
  {
    id: 'TT-k',
    file: 'KobCondAsk',
    run: { [T_TRL]: ['NTT19', 'NTT19b'] },
    note: 'update, trail: the evidence bid justifies k >= 1 steps (rp >= stop + step + gap; k = 0 drains keeperTip and resets trailWait, k < 0 moves the stop down)',
    edits: [del('            require(k >= 1);\n')],
  },
  {
    id: 'TT-cap',
    file: 'KobCondAsk',
    test: T_LC,
    expect: ['NT18b'],
    note: 'update, trail: the ratchet is capped below tpPrice',
    edits: [del('                if (kt < k) { k = kt; }\n')],
  },
  {
    id: 'TT-wait',
    file: 'KobCondAsk',
    test: T_TM,
    expect: ['NT15'],
    note: 'update, trail: at most once per trailWait DAA (CSV)',
    edits: [del('            require(this.ageDaa >= trailWait);\n')],
  },
  {
    id: 'TT-step',
    file: 'KobCondAsk',
    hold: { [T_TM]: ['NT19'], [T_ARM]: ['NTU06'] },
    note: 'update, trail: trailStep > 0 (a non-trailing order divides by trailStep = 0 and fails anyway)',
    edits: [del('            require(trailStep > 0);\n')],
  },
  {
    id: 'TU-armed',
    file: 'KobCondAsk',
    test: T_TM,
    expect: ['NT14'],
    note: 'update only while unarmed',
    edits: [rxDel('    entry update(int ev, int tk) {', /^\s*require\(armed == 0\);$/m)],
  },
  {
    id: 'TU-own',
    file: 'KobCondAsk',
    run: { [T_ARM]: ['NTU23'], [T_TRL]: ['NTT23'], [T_TM]: ['NT13'] },
    note: 'update spends no token input owned by the order (bounded scan; the evidence fill brings foreign token inputs)',
    edits: [del('        noStrays(selfId, -1);\n')],
  },
  // ---- touch trigger: KobIfdBid touchBid (buy-stop entry armed inside its fill or by update)
  ...touchMutations({
    prefix: 'TI',
    file: 'KobIfdBid',
    fn: 'function touchBid(int ev) : int {',
    what: 'touchBid (buy-stop entry)',
    runs: on3x3({
      push08: { [T_IF]: ['NTI10'], [T_IA]: ['NTJ10', 'NTJ11'] },
      npos: { run: { [T_IF]: ['NTI11b'], [T_IA]: ['NTJ11b'] }, inputOnly: ['NTI11b', 'NTJ11b'] },
      tpl: { [T_IF]: ['NTI17'], [T_IA]: ['NTJ17'] },
      p2sh: { [T_IF]: ['NTI18'], [T_IA]: ['NTJ18'] },
      token: { [T_IF]: ['NTI07'], [T_IA]: ['NTJ07'] },
      scale: { [T_IF]: ['NTI08'], [T_IA]: ['NTJ08'] },
      mintouch: { [T_IF]: ['NTI09'], [T_IA]: ['NTJ09'] },
      slope: { [T_IF]: ['NTI05'], [T_IA]: ['NTJ05'] },
      cltv: { [T_IF]: ['NTI01', 'NTI03', 'NTI04'], [T_IA]: ['NTJ01', 'NTJ03', 'NTJ04'] },
      interval: { [T_IF]: ['NTI04'], [T_IA]: ['NTJ04'] },
      ivpos: { [T_IF]: ['NTI04n2', 'NTI04n3'], [T_IA]: ['NTJ04n2', 'NTJ04n3'] },
      active: { [T_IF]: ['NTI03'], [T_IA]: ['NTJ03'] },
      // In the entry's fill only the evidence bid moves (the token program refuses the mix).
      bidext: { run: { [T_AUD]: ['NAUD-EXT-IB1', 'NAUD-EXT-IB2'] }, inputOnly: ['NAUD-EXT-IB2'] },
    }),
  }),
  {
    id: 'TI-auc',
    file: 'KobIfdBid',
    test: T_IFD,
    expect: ['NI16b'],
    note: 'buy-stop entry armed inside its fill with an auction: the fill pays the stop (the auction opens at the trigger)',
    edits: [
      del(`                    if (bandDaa > 0) {
                        p = entryStop;
                    }
`),
    ],
  },
  {
    id: 'TI-rule',
    file: 'KobIfdBid',
    test: T_IF,
    expect: ['NTI19'],
    note: 'fill, unarmed stop entry: the evidence bid quotes >= entryStop',
    edits: [rx('    entry fill(', /require\(touchBid\(ev\) >= entryStop\);/, 'require(touchBid(ev) >= 0);')],
  },
  {
    id: 'TJ-rule',
    file: 'KobIfdBid',
    test: T_IA,
    expect: ['NTJ19'],
    note: 'update: the evidence bid quotes >= entryStop',
    edits: [rx('    entry update(int ev) {', /require\(touchBid\(ev\) >= entryStop\);/, 'require(touchBid(ev) >= 0);')],
  },
  {
    id: 'TJ-own',
    file: 'KobIfdBid',
    test: T_IA,
    expect: ['NTJ23'],
    note: 'update spends no token input owned by the entry (bounded scan; the evidence fill brings foreign token inputs)',
    edits: [rxDel('    entry update(int ev) {', /^\s*noStrays\(selfId\);$/m)],
  },
  // ---- update arms only an entry with an amount to buy and its stop on the limit's side
  // A merge keeps an armed entry's band origin.
  {
    id: 'TJ-amount',
    file: 'KobIfdBid',
    test: T_IA,
    expect: ['NTJ24'],
    note: 'update: the entry has an amount to fill (an empty repeating entry would pay keeperTip for a useless arm)',
    edits: [rxDel('    entry update(int ev) {', /^\s*require\(amountLeft > 0\);$/m)],
  },
  {
    id: 'TJ-limit',
    file: 'KobIfdBid',
    test: T_IA,
    expect: ['NTJ25'],
    note: "update: the stop is on the limit's side (entryStop <= price; else no fill can follow the arm)",
    edits: [rxDel('    entry update(int ev) {', /^\s*require\(entryStop <= price\);$/m)],
  },
  {
    id: 'TJ-origin',
    file: 'KobIfdBid',
    test: T_RPT,
    expect: ['NRP29'],
    note: 'merge into an entry armed by update (armed 1, band): the continuation records the band origin (else the auction restarts)',
    edits: [rep('if (armed == 1 && bandDaa > 0) {', 'if (armed == 1 && bandDaa < 0) {')],
  },

  // ============================= base units, rounding, minFill, tip, merge
  // ---- KobAsk
  {
    id: 'V-A-minfill',
    file: 'KobAsk',
    test: T_MIN,
    expect: ['V3A01'],
    note: 'minFill: n >= minFill unless the fill takes everything left',
    edits: [del('            require(n >= minFill || n == amountLeft);\n')],
  },
  {
    id: 'V-A-ceil',
    file: 'KobAsk',
    test: T_RND,
    expect: ['V3A02'],
    note: "the maker's proceeds are rounded up (quoteOf c = scale - 1 -> 0)",
    edits: [rep('int allIn = quoteOf(n, p - tip, scale - 1);', 'int allIn = quoteOf(n, p - tip, 0);')],
  },
  {
    id: 'V-A-tip',
    file: 'KobAsk',
    test: T_TIP,
    expect: ['V3A03', 'V3A04'],
    note: 'the price (also a decayed one) covers the tip: p >= tip (else the all-in proceeds are negative)',
    edits: [del('            require(p >= tip);\n')],
  },
  {
    id: 'V-A-custody',
    file: 'KobAsk',
    test: T_STRAY,
    expect: ['NS2'],
    note: 'the custody holds exactly amountLeft base units (a dust UTXO sent to the ask cannot stand in for it; NS1 is also refused by the stray scan)',
    edits: [del('        require(tinAmount == amountLeft);\n')],
  },
  // ---- KobBid
  {
    id: 'V-B-minfill',
    file: 'KobBid',
    test: T_MIN,
    expect: ['V3B01', 'V3B08', 'V3B08b', 'V3B09'],
    note: 'minFill: n >= minFill unless the fill takes all the buying power left (less than one base unit funded after it)',
    edits: [del('        require(n >= minFill || spare < (rate + scale - 1) / scale);\n')],
  },
  {
    id: 'V-B-minfill-end',
    file: 'KobBid',
    test: T_MIN,
    expect: ['V3B08', 'V3B08b', 'V3B09'],
    note: 'the pre-fix rule (exempt whenever the bid ends, less than one minimum fill left) lets a small fill end a bid funded for under two minimum fills (KobBid 242aaae3 on testnet-10)',
    edits: [rep('        require(n >= minFill || spare < (rate + scale - 1) / scale);', '        require(n >= minFill || !canContinue);')],
  },
  {
    id: 'V-B-minfill-one',
    file: 'KobBid',
    test: T_MIN,
    expect: ['V3B09'],
    note: 'the exemption is strict: a fill that leaves exactly one base unit of buying power is not exempt (< -> <=)',
    edits: [rep('spare < (rate + scale - 1) / scale', 'spare <= (rate + scale - 1) / scale')],
  },
  {
    id: 'V-B-minpos',
    file: 'KobBid',
    test: T_MIN,
    expect: ['V3B02'],
    note: 'minFill > 0 (a zero minimum would let fills of one base unit drain the escrow into delivery carriers)',
    edits: [del('        require(minFill > 0);\n')],
  },
  {
    id: 'V-B-floor',
    file: 'KobBid',
    test: T_RND,
    expect: ['V3B03', 'V3B03b'],
    note: "the maker's spend is rounded down (quoteOf c = 0 -> scale - 1)",
    edits: [rep('int allIn = quoteOf(n, p + tip, 0);', 'int allIn = quoteOf(n, p + tip, scale - 1);')],
  },
  {
    id: 'V-B-ceil',
    file: 'KobBid',
    test: T_RND,
    expect: ['V3B04'],
    note: 'the escrow budget a fill consumes is rounded up (quoteOf c = scale - 1 -> 0): split fills never buy more than the escrow funds',
    edits: [rep('int used = quoteOf(n, rate, scale - 1);', 'int used = quoteOf(n, rate, 0);')],
  },
  {
    id: 'V-B-fok',
    file: 'KobBid',
    test: T_FOK,
    expect: ['V3B06'],
    note: 'FOK: the fill leaves less buying power than one minimum fill',
    edits: [del('            require(tif != TIF_FOK || !canContinue);\n')],
  },
  // ---- KobCondAsk
  {
    id: 'V-CA-minfill',
    file: 'KobCondAsk',
    test: T_MIN,
    expect: ['V3CA01'],
    note: 'minFill: n >= minFill unless the fill takes everything left',
    edits: [del('            require(n >= minFill || n == amountLeft);\n')],
  },
  {
    id: 'V-CA-ceil',
    file: 'KobCondAsk',
    test: T_RND,
    expect: ['V3CA02'],
    note: "the maker's proceeds are rounded up (quoteOf c = scale - 1 -> 0)",
    edits: [rep('int allIn = quoteOf(n, legPrice - tip, scale - 1);', 'int allIn = quoteOf(n, legPrice - tip, 0);')],
  },
  {
    id: 'V-CA-tip',
    file: 'KobCondAsk',
    test: T_TIP,
    expect: ['V3CA03a', 'V3CA03b', 'V3CA03c'],
    note: 'the leg price covers the tip: legPrice >= tip (TP leg, stop leg, stop auction)',
    edits: [del('            require(legPrice >= tip);\n')],
  },
  {
    id: 'V-CA-rb',
    file: 'KobCondAsk',
    test: T_RND,
    expect: ['V3CA04'],
    note: 'repeat merge: the budget returned to the entry is rounded up (quoteOf c = scale - 1 -> 0; the entry rounds the same way)',
    edits: [rep('rptBudget = quoteOf(n, rptPrice, scale - 1);', 'rptBudget = quoteOf(n, rptPrice, 0);')],
  },
  {
    id: 'V-CA-08',
    file: 'KobCondAsk',
    run: { [T_MRG]: ['V3CA08'] },
    inputOnly: ['V3CA08'],
    hold: { [T_RPT]: ['NRP28'], [T_MRG]: ['V3CA07'] },
    note: "repeat merge: the entry's sigscript starts with 0x08 (V3CA08: the merge argument as a 9-byte push, bytes [1..9) = the merge value; the entry refuses its own 9-byte argument, so the exit's flip is input-only) (NRP28, a minimal index push, is also refused by the merge-value comparison; V3CA07, a negative 8-byte index, by the entry's own update; V-CA-08x removes both)",
    edits: [del('                require(OpTxInputScriptSigSubstr(pin, 0, 1) == byte[](0x08));\n')],
  },
  {
    id: 'V-CA-08x',
    file: 'KobCondAsk',
    test: T_RPT,
    expect: ['NRP28'],
    note: "repeat merge: the 0x08 first byte and the merge value of the entry's sigscript removed together (the entry's arming update read as a merge)",
    edits: [
      del('                require(OpTxInputScriptSigSubstr(pin, 0, 1) == byte[](0x08));\n'),
      del('                require(int(byte[8](OpTxInputScriptSigSubstr(pin, 1, 9))) == 0 - (self * MERGE_K + n));'),
    ],
  },
  {
    id: 'V-CA-parent',
    file: 'KobCondAsk',
    run: { [T_MRG]: ['V3CA05'] },
    hold: { [T_RPT]: ['NRP22'] },
    note: "update never next to the repeat entry (OpCovInputCount(parent) == 0): an 8-byte ev push would alias the merge amount (NRP22, a minimal push, is also refused by the entry's 0x08 check)",
    edits: [del('        require(OpCovInputCount(parent) == 0);\n')],
  },
  {
    id: 'V-CA-mergek',
    file: 'KobCondAsk',
    test: T_MRG,
    expect: ['V3CA09'],
    note: "re-arm: the exit sells n < 2^53 (the merge argument -(self * 2^53 + n) names this input and n only then: an exit of 2^53 + m at input i reads the merge of the booked exit at input i + 1 as its own)",
    edits: [del('                require(n < MERGE_K);\n')],
  },
  // ---- KobIfdBid
  {
    id: 'V-IB-minfill',
    file: 'KobIfdBid',
    run: { [T_MIN]: ['V3IB01'], [T_IFD]: ['NI18'] },
    note: 'minFill: n >= minFill unless the fill takes everything left',
    edits: [del('            require(n >= minFill || n == amountLeft);\n')],
  },
  {
    id: 'V-IB-floor',
    file: 'KobIfdBid',
    test: T_RND,
    expect: ['V3IB02', 'V3IB02b'],
    note: "the maker's spend is rounded down (quoteOf c = 0 -> scale - 1)",
    edits: [rep('int spend = quoteOf(n, p + tip, 0);', 'int spend = quoteOf(n, p + tip, scale - 1);')],
  },
  {
    id: 'V-IB-mergek',
    file: 'KobIfdBid',
    test: T_MRG,
    expect: ['V3IB03'],
    note: 'booking: a booked exit amount is below 2^53 (the merge argument -(k * 2^53 + m) must name it)',
    edits: [del('                require(n < MERGE_K);\n')],
  },
  {
    id: 'V-IB-mceil',
    file: 'KobIfdBid',
    test: T_RND,
    expect: ['V3IB05'],
    note: 'merge floor: the budget of m is rounded up (quoteOf c = scale - 1 -> 0; the exit rounds the same way)',
    edits: [rep('floor = tx.inputs[self].value + quoteOf(m, rate, scale - 1);', 'floor = tx.inputs[self].value + quoteOf(m, rate, 0);')],
  },
  {
    id: 'V-IB-08',
    file: 'KobIfdBid',
    run: { [T_MRG]: ['V3IB06'] },
    hold: { [T_RPT]: ['NRP22'] },
    note: "merge: the exit's sigscript starts with 0x08 (a refund whose nb = 0 is pushed with OP_PUSHDATA1 reads 8 at [1..9)) (NRP22: the exit's minimal update push also fails the amount comparison)",
    edits: [del('            require(OpTxInputScriptSigSubstr(k, 0, 1) == byte[](0x08));\n')],
  },

  // ============================= every require of the four templates
  // ---- KobAsk / KobBid (the unwitnessable ones are in the header)
  { id: "AU-A-1", file: "KobAsk", run: { [T_AU_A]: ["NAU-A03"] }, note: "tplRs: the custody input is the P2SH of the holder script it pushes (a planted UTXO of the token covenant id)", edits: [del("        require(tx.inputs[idx].scriptPubKey == byte[](new ScriptPubKeyP2SHFromRedeemScript(rs)));\n")] },
  { id: "AU-A-2", file: "KobAsk", run: { [T_AU_A]: ["NAU-A04"] }, note: "tplRs: the custody's template is the token's (a planted P2SH of a look-alike template)", edits: [del("        require(blake3(byte[](pre as byte[8]) + rs.slice(0, pre) + byte[](suf as byte[8]) + rs.slice(pre + stLen, size)) == tpl);\n")] },
  { id: "AU-A-3", file: "KobAsk", run: { [T_AU_A]: ["NAU-A22"] }, inputOnly: ["NAU-A22"], note: "noStrays bound: at most MAX_TOK_IN = 8 token inputs (a 9th is not scanned; the KCC-20 program refuses a 9th input on its own, so only the ask flips)", edits: [del("        require(cnt <= MAX_TOK_IN);\n")] },
  { id: "AU-A-S0", file: "KobAsk", run: { [T_AU_A]: ["NAU-AS0"] }, note: "noStrays scan slot 0: a stray of the ask at token slot 0 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x0, e0, e0 + 32)) != me);", 'require(true);')] },
  { id: "AU-A-S1", file: "KobAsk", run: { [T_AU_A]: ["NAU-AS1"] }, note: "noStrays scan slot 1: a stray of the ask at token slot 1 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x1, e1, e1 + 32)) != me);", 'require(true);')] },
  { id: "AU-A-S2", file: "KobAsk", run: { [T_AU_A]: ["NAU-AS2"] }, note: "noStrays scan slot 2: a stray of the ask at token slot 2 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x2, e2, e2 + 32)) != me);", 'require(true);')] },
  { id: "AU-A-S3", file: "KobAsk", run: { [T_AU_A]: ["NAU-AS3"] }, note: "noStrays scan slot 3: a stray of the ask at token slot 3 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x3, e3, e3 + 32)) != me);", 'require(true);')] },
  { id: "AU-A-S4", file: "KobAsk", run: { [T_AU_A]: ["NAU-AS4"] }, note: "noStrays scan slot 4: a stray of the ask at token slot 4 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x4, e4, e4 + 32)) != me);", 'require(true);')] },
  { id: "AU-A-S5", file: "KobAsk", run: { [T_AU_A]: ["NAU-AS5"] }, note: "noStrays scan slot 5: a stray of the ask at token slot 5 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x5, e5, e5 + 32)) != me);", 'require(true);')] },
  { id: "AU-A-S6", file: "KobAsk", run: { [T_AU_A]: ["NAU-AS6"] }, note: "noStrays scan slot 6: a stray of the ask at token slot 6 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x6, e6, e6 + 32)) != me);", 'require(true);')] },
  { id: "AU-A-S7", file: "KobAsk", run: { [T_AU_A]: ["NAU-AS7"] }, note: "noStrays scan slot 7: a stray of the ask at token slot 7 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x7, e7, e7 + 32)) != me);", 'require(true);')] },
  { id: "AU-A-4", file: "KobAsk", run: { [T_AU_A]: ["NAU-A01"] }, note: "the ask is the only input of its covenant id (a sibling UTXO of the id beside the fill)", edits: [del("        require(OpCovInputCount(selfId) == 1);\n")] },
  { id: "AU-A-5", file: "KobAsk", run: { [T_AU_A]: ["NAU-A02"] }, note: "the custody carries the token covenant id (not a UTXO of another token of the same program owned by the ask)", edits: [del("        require(OpInputCovenantId(tokenIn) == tokenCovId);\n")] },
  { id: "AU-A-6", file: "KobAsk", run: { [T_AU_A]: ["NAU-A05"] }, note: "the custody is owned by this ask's covenant id (not tokens of another id: the ask's real custody would be orphaned)", edits: [del("        require(byte[32](tin.slice(10, 42)) == selfId);\n")] },
  { id: "AU-A-7", file: "KobAsk", run: { [T_AU_A]: ["NAU-A06"] }, note: "the custody has owner scheme covenant id and borrowing disabled with a zero guard (0x040100 and 32 zero bytes)", edits: [del("        require(tin.slice(43, 79) == byte[](0x04010020) + byte[](0 as byte[8]) + byte[](0 as byte[8]) + byte[](0 as byte[8]) + byte[](0 as byte[8])); // row 2: scheme 4, borrowing off, zero guard\n")] },
  { id: "AU-A-8", file: "KobAsk", run: { [T_AU_A]: ["NAU-A07"] }, note: "the custody carries the order's extension commitment (another commitment is another token)", edits: [del("        require(byte[32](tin.slice(80, 112)) == extensionCommitment);\n")] },
  { id: "AU-A-9", file: "KobAsk", run: { [T_AK]: ["NC8","NC9","NC8b"], [T_TCE]: ["NC3","NC4"] }, note: "refund only once due: min(expiryDaa, 90 days idle, IOC / FOK kill)", edits: [del("            require(tx.daa >= idleEnd);\n")] },
  { id: "AU-A-10", file: "KobAsk", run: { [T_AU_A]: ["NAU-A08"] }, note: "a refund leaves no output bound to the ask's covenant id (a keeper's UTXO of the id would own every later stray)", edits: [rep("            require(refundTip >= 0);\n            require(OpCovOutputCount(selfId) == 0);\n", "            require(refundTip >= 0);\n")] },
  { id: "AU-A-11", file: "KobAsk", run: { [T_TCE]: ["NC6"] }, note: "refund: the maker gets the carriers minus at most refundTip", edits: [del("            require(tx.outputs[self].value + refundTip >= carriers);\n")] },
  { id: "AU-A-12", file: "KobAsk", run: { [T_TCE]: ["NT-ACT"] }, note: "no fill before activeFrom", edits: [del("            require(tx.daa >= activeFrom);\n")] },
  { id: "AU-A-13", file: "KobAsk", hold: { [T_AU_A]: ["NAU-A10"] }, note: "fill n > 0 (NAU-A10, n = -1, is also refused by n >= minFill || n == amountLeft; AU-A-13x removes both)", edits: [del("            require(n > 0);\n")] },
  { id: "AU-A-13x", file: "KobAsk", run: { [T_AU_A]: ["NAU-A10"] }, note: "n > 0 and the minFill rule removed together: a fill of n = -1 (the taker adds a unit, the maker is paid nothing)", edits: [del("            require(n > 0);\n"), del("            require(n >= minFill || n == amountLeft);\n")] },
  { id: "AU-A-14", file: "KobAsk", run: { [T_AU_A]: ["NAU-A11"] }, note: "scale > 0 (hostile field: an ask at a negative scale sells for nothing)", edits: [del("            require(scale > 0);\n")] },
  { id: "AU-A-15", file: "KobAsk", run: { [T_LIM]: ["NF7"] }, note: "tip >= 0 (hostile field)", edits: [del("            require(tip >= 0);\n")] },
  { id: "AU-A-16", file: "KobAsk", run: { [T_AU_A]: ["NAU-A09"] }, note: "n <= amountLeft: a fill cannot claim more than the ask holds (an evidence fill of 1 base unit claiming minTouch would arm a stop)", edits: [del("            require(n <= amountLeft);\n")] },
  { id: "AU-A-17", file: "KobAsk", run: { [T_TV]: ["NV1"] }, note: "TWAP: the UTXO is >= interval DAA old (CSV)", edits: [del("                require(this.ageDaa >= interval);\n")] },
  { id: "AU-A-18", file: "KobAsk", run: { [T_TV]: ["NV2"] }, note: "TWAP: n <= maxFill", edits: [del("            require(maxFill == 0 || n <= maxFill);\n")] },
  { id: "AU-A-19", file: "KobAsk", run: { [T_TV]: ["NV7"] }, note: "decay: slope > 0 (a rising ask would reward understated time)", edits: [del("                require(slope > 0);\n")] },
  { id: "AU-A-20", file: "KobAsk", run: { [T_AU_A]: ["NAU-A12"] }, note: "decay: decayStep > 0 (a negative step makes the price rise: would reward understated time)", edits: [del("                require(decayStep > 0);\n")] },
  { id: "AU-A-21", file: "KobAsk", run: { [T_AK]: ["NM3"], [T_TV]: ["NV5"] }, note: "decay: tx.daa >= t (CLTV proves the decay time)", edits: [del("                require(tx.daa >= t);\n")] },
  { id: "AU-A-22", file: "KobAsk", run: { [T_AU_A]: ["NAU-A13"] }, note: "decay: t >= origin (a time before the origin is refused; it could only keep or raise the price)", edits: [del("                require(t >= origin);\n")] },
  { id: "AU-A-23", file: "KobAsk", run: { [T_LIM]: ["NF9"] }, note: "positional payout: output i pays P2PK(maker)", edits: [del("            require(tx.outputs[self].scriptPubKey == byte[](new ScriptPubKeyP2PK(maker)));\n")] },
  { id: "AU-A-24", file: "KobAsk", run: { [T_AU_A]: ["NAU-A14"] }, note: "GTC rest: exactly one output bound to the ask's id (no second UTXO of the id for the taker)", edits: [del("                require(OpCovOutputCount(selfId) == 1);\n")] },
  { id: "AU-A-25", file: "KobAsk", run: { [T_AU_A]: ["NAU-A15"] }, note: "GTC rest: the continuation is this script with amountLeft - n (not a repriced ask)", edits: [del("                require(tx.outputs[selfOut].scriptPubKey == contSpk(amountLeft - n));\n")] },
  { id: "AU-A-26", file: "KobAsk", run: { [T_LIM]: ["NF10"] }, note: "GTC rest: the continuation keeps the order's carrier", edits: [del("                require(tx.outputs[selfOut].value >= tx.inputs[self].value);\n")] },
  { id: "AU-A-27", file: "KobAsk", run: { [T_AU_A]: ["NAU-A16"] }, note: "GTC rest: the rest custody keeps its carrier", edits: [rep("                require(tx.outputs[selfOut].value >= tx.inputs[self].value);\n                require(tx.outputs[tokOut].value >= tx.inputs[tokenIn].value);\n", "                require(tx.outputs[selfOut].value >= tx.inputs[self].value);\n")] },
  { id: "AU-A-28", file: "KobAsk", run: { [T_LIM]: ["NF1","NF2"], [T_TV]: ["NV6"], [T_RND]: ["V3A02"] }, note: "partial fill: the maker gets at least the all-in proceeds", edits: [del("                require(tx.outputs[self].value >= allIn);\n")] },
  { id: "AU-A-29", file: "KobAsk", run: { [T_AU_A]: ["NAU-A17"] }, note: "FOK: a fill that leaves tokens unsold is refused", edits: [del("                require(tif != TIF_FOK || outAmount == 0);\n")] },
  { id: "AU-A-30", file: "KobAsk", run: { [T_AU_A]: ["NAU-A18"] }, note: "termination (IOC, sold out): no output bound to the ask's id", edits: [del("                require(OpCovOutputCount(selfId) == 0);\n")] },
  { id: "AU-A-31", file: "KobAsk", run: { [T_AU_A]: ["NAU-A19"] }, note: "IOC return: the returned rest keeps the custody's carrier", edits: [del("                    require(tx.outputs[tokOut].value >= tx.inputs[tokenIn].value);\n")] },
  { id: "AU-A-32", file: "KobAsk", run: { [T_AK]: ["NM1"] }, note: "IOC: the maker gets the all-in proceeds plus the order carrier", edits: [del("                    require(tx.outputs[self].value >= allIn + tx.inputs[self].value);\n")] },
  { id: "AU-A-33", file: "KobAsk", run: { [T_AU_A]: ["NAU-A20"] }, note: "sold out: the maker gets the all-in proceeds plus both carriers", edits: [del("                    require(tx.outputs[self].value >= allIn + carriers);\n")] },
  { id: "AU-A-34", file: "KobAsk", run: { [T_TCE]: ["NT-IOC2"] }, note: "the one token output (rest, IOC return, refund) is pinned: the custody template with the expected state", edits: [del("            require(tx.outputs[outIdx].scriptPubKey == byte[](new ScriptPubKeyP2SHFromRedeemScript(\n                trs.slice(0, tplPrefixLen) + byte[](0x08) + byte[](outAmount as byte[8]) + byte[](0x20) + byte[](outOwner)\n                    + byte[](0x01) + byte[](outScheme) + byte[](0x010020) + tin.slice(47, 79)\n                    + byte[](0x20) + tin.slice(80, 112) + trs.slice(tplPrefixLen + 112, trs.length)\n            )));\n")] },
  { id: "AU-A-35", file: "KobAsk", run: { [T_AU_A]: ["NAU-A21"] }, note: "the pinned token output is bound to the token covenant (an unbound copy of the holder script would let the taker take the rest)", edits: [del("            require(OpOutputCovenantId(outIdx) == tokenCovId);\n")] },
  { id: "AU-A-36", file: "KobAsk", run: { [T_TCE]: ["NC1"] }, note: "cancel: SIGHASH_ALL only", edits: [del("        require(sb[64] == SIGHASH_ALL);\n")] },
  { id: "AU-A-37", file: "KobAsk", run: { [T_TCE]: ["NC2"] }, note: "cancel: the maker's signature", edits: [del("        require(checkSig(s, maker));\n")] },
  { id: "AU-B-1", file: "KobBid", run: { [T_AU_B]: ["NAU-B26"] }, inputOnly: ["NAU-B26"], note: "noStrays bound: at most MAX_TOK_IN = 8 token inputs (a 9th is not scanned; the KCC-20 program refuses a 9th input on its own, so only the bid flips)", edits: [del("        require(cnt <= MAX_TOK_IN);\n")] },
  { id: "AU-B-S0", file: "KobBid", run: { [T_AU_B]: ["NAU-BS0"], [M_SLOTS]: ["NSS0"] }, note: "noStrays scan slot 0: a stray of the bid at token slot 0 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x0, e0, e0 + 32)) != me);", 'require(true);')] },
  { id: "AU-B-S1", file: "KobBid", run: { [T_AU_B]: ["NAU-BS1"], [M_SLOTS]: ["NSS1"] }, note: "noStrays scan slot 1: a stray of the bid at token slot 1 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x1, e1, e1 + 32)) != me);", 'require(true);')] },
  { id: "AU-B-S2", file: "KobBid", run: { [T_AU_B]: ["NAU-BS2"], [M_SLOTS]: ["NSS2"] }, note: "noStrays scan slot 2: a stray of the bid at token slot 2 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x2, e2, e2 + 32)) != me);", 'require(true);')] },
  { id: "AU-B-S3", file: "KobBid", run: { [T_AU_B]: ["NAU-BS3"], [M_SLOTS]: ["NSS3"] }, note: "noStrays scan slot 3: a stray of the bid at token slot 3 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x3, e3, e3 + 32)) != me);", 'require(true);')] },
  { id: "AU-B-S4", file: "KobBid", run: { [T_AU_B]: ["NAU-BS4"], [M_SLOTS]: ["NSS4"] }, note: "noStrays scan slot 4: a stray of the bid at token slot 4 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x4, e4, e4 + 32)) != me);", 'require(true);')] },
  { id: "AU-B-S5", file: "KobBid", run: { [T_AU_B]: ["NAU-BS5"], [M_SLOTS]: ["NSS5"] }, note: "noStrays scan slot 5: a stray of the bid at token slot 5 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x5, e5, e5 + 32)) != me);", 'require(true);')] },
  { id: "AU-B-S6", file: "KobBid", run: { [T_AU_B]: ["NAU-BS6"], [M_SLOTS]: ["NSS6"] }, note: "noStrays scan slot 6: a stray of the bid at token slot 6 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x6, e6, e6 + 32)) != me);", 'require(true);')] },
  { id: "AU-B-S7", file: "KobBid", run: { [T_AU_B]: ["NAU-BS7"], [M_SLOTS]: ["NSS7"] }, note: "noStrays scan slot 7: a stray of the bid at token slot 7 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x7, e7, e7 + 32)) != me);", 'require(true);')] },
  { id: "AU-B-2", file: "KobBid", run: { [T_AU_B]: ["NAU-B01"] }, note: "the bid is the only input of its covenant id (a sibling UTXO of the id beside the fill)", edits: [rep("        int self = this.activeInputIndex;\n        byte[32] selfId = OpInputCovenantId(self);\n        require(OpCovInputCount(selfId) == 1);\n", "        int self = this.activeInputIndex;\n        byte[32] selfId = OpInputCovenantId(self);\n")] },
  { id: "AU-B-3", file: "KobBid", run: { [T_AU_B]: ["NAU-B02"] }, note: "no fill before activeFrom", edits: [del("        require(tx.daa >= activeFrom);\n")] },
  { id: "AU-B-4", file: "KobBid", run: { [T_AU_B]: ["NAU-B03"] }, note: "fill n > 0 (a zero fill would close an exhausted bid before its expiry)", edits: [del("        require(n > 0);\n")] },
  { id: "AU-B-5", file: "KobBid", run: { [T_AU_B]: ["NAU-B04"] }, note: "scale > 0 (hostile field: a negative scale turns the quote negative)", edits: [del("        require(scale > 0);\n")] },
  { id: "AU-B-6", file: "KobBid", run: { [T_AU_B]: ["NAU-B05"] }, note: "tip >= 0 (hostile field: the bid would pay below its quoted price)", edits: [del("        require(tip >= 0);\n")] },
  { id: "AU-B-7", file: "KobBid", hold: { [T_AU_B]: ["NAU-B06"] }, note: "reserve >= 0 (hostile field; defence in depth since the delivery modes: the terminal fill's rem + onDelivery >= 0 also refuses the underfunded IOC fill of NAU-B06; AU-B-7x removes both)", edits: [del("        require(reserve >= 0);\n")] },
  { id: "AU-B-7x", file: "KobBid", run: { [T_AU_B]: ["NAU-B06"] }, note: "reserve >= 0 and rem + onDelivery >= 0 removed together: a negative reserve lets an IOC bid funded short of the fill's budget fill", edits: [del("        require(reserve >= 0);\n"), del("                require(rem + onDelivery >= 0);\n")] },
  { id: "AU-B-8", file: "KobBid", run: { [T_AU_B]: ["NAU-B07"] }, note: "deliveryCarrier >= 0 (hostile field)", edits: [del("        require(deliveryCarrier >= 0);\n")] },
  { id: "AU-B-9", file: "KobBid", run: { [T_TV]: ["NV3"] }, note: "DCA: the UTXO is >= interval DAA old (CSV)", edits: [del("            require(this.ageDaa >= interval);\n")] },
  { id: "AU-B-10", file: "KobBid", run: { [T_TV]: ["NV4"] }, note: "DCA: n <= maxFill", edits: [del("        require(maxFill == 0 || n <= maxFill);\n")] },
  { id: "AU-B-11", file: "KobBid", run: { [T_AU_B]: ["NAU-B08"] }, note: "rising: slope > 0 (a falling bid would reward understated time)", edits: [del("            require(slope > 0);\n")] },
  { id: "AU-B-12", file: "KobBid", run: { [T_AU_B]: ["NAU-B09"] }, note: "rising: decayStep > 0 (a negative step makes the price fall: would reward understated time)", edits: [del("            require(decayStep > 0);\n")] },
  { id: "AU-B-13", file: "KobBid", run: { [T_TV]: ["NV9"] }, note: "rising: tx.daa >= t (CLTV proves the time)", edits: [del("            require(tx.daa >= t);\n")] },
  { id: "AU-B-14", file: "KobBid", run: { [T_AU_B]: ["NAU-B10"] }, note: "rising: t >= origin (a time before the origin is refused; it could only keep or lower the price)", edits: [del("            require(t >= origin);\n")] },
  { id: "AU-B-15", file: "KobBid", run: { [T_AU_B]: ["NAU-B11"] }, note: "a fill never spends the reserve: left >= reserve", edits: [del("        require(left >= reserve);\n")] },
  { id: "AU-B-16", file: "KobBid", run: { [T_AU_B]: ["NAU-B12"] }, note: "the delivery template is read from a token input of this token (the bytes are also hash-pinned, so a same-program source of another covenant gains nothing; the check pins the source)", edits: [del("        require(OpInputCovenantId(idx) == tokenCovId);\n")] },
  { id: "AU-B-17", file: "KobBid", run: { [T_AU_B]: ["NAU-B13"] }, note: "the delivery template's hash is the token's (a planted look-alike would give the maker an anyone-can-spend fake)", edits: [del("        require(blake3(byte[](tplPrefixLen as byte[8]) + rs.slice(0, tplPrefixLen) + byte[](tplSuffixLen as byte[8]) + rs.slice(tplPrefixLen + 112, size)) == tokenTplHash);\n")] },
  { id: "AU-B-18", file: "KobBid", run: { [T_AU_B]: ["NAU-B14"], [M_NEG]: ["NM01","NC01","NC09","NT01","NF05"] }, note: "positional delivery: output i is the holder of exactly n base units owned by the maker", edits: [del("        require(tx.outputs[self].scriptPubKey == byte[](new ScriptPubKeyP2SHFromRedeemScript(\n            tpre + byte[](0x08) + byte[](total as byte[8]) + byte[](0x20) + byte[](outOwner) + mid\n                + byte[](0x20) + extensionCommitment + tsuf\n        )));\n")] },
  { id: "AU-B-19", file: "KobBid", run: { [T_AU_B]: ["NAU-B15"] }, note: "the delivery is bound to the token covenant (an unbound copy of the holder script delivers nothing)", edits: [del("        require(OpOutputCovenantId(self) == tokenCovId);\n")] },
  { id: "AU-B-20", file: "KobBid", run: { [T_AU_B]: ["NAU-B16"] }, note: "GTC continuation: exactly one output bound to the bid's id", edits: [del("            require(OpCovOutputCount(selfId) == 1);\n")] },
  { id: "AU-B-21", file: "KobBid", run: { [T_AU_B]: ["NAU-B17"], [M_NEG]: ["NC06"] }, note: "GTC continuation: this script (not a bid of the taker)", edits: [del("            require(tx.outputs[selfOut].scriptPubKey == contSpk(nextBought));\n")] },
  { id: "AU-B-22", file: "KobBid", run: { [T_LIM]: ["NF5","NF6"], [M_NEG]: ["NM07","NM07b","NC08","NT11"] }, note: "GTC continuation: exactly the unused escrow", edits: [del("            require(tx.outputs[selfOut].value == left - released);\n")] },
  { id: "AU-B-23", file: "KobBid", run: { [T_LIM]: ["NF4"], [T_RND]: ["V3B03"], [M_NEG]: ["NC07"] }, note: "GTC: the delivery carries the carrier plus the budget not spent", edits: [del("            require(tx.outputs[self].value >= haveKas + onDelivery + used - allIn);\n")] },
  { id: "AU-B-24", file: "KobBid", run: { [T_AU_B]: ["NAU-B18"] }, note: "termination: no output bound to the bid's id", edits: [del("            require(OpCovOutputCount(selfId) == 0);\n")] },
  { id: "AU-B-25", file: "KobBid", run: { [T_LIM]: ["NF3"], [T_TV]: ["NV8"], [T_BR]: ["BR28"], [M_NEG]: ["NC12"] }, note: "termination below REFUND_MIN: everything not spent rides on the delivery", edits: [del("                require(tx.outputs[self].value >= haveKas + rem + onDelivery);\n")] },
  { id: "AU-B-26", file: "KobBid", run: { [T_AU_B]: ["NAU-B24"] }, note: "cancel: SIGHASH_ALL only", edits: [del("        require(sb[64] == SIGHASH_ALL);\n")] },
  { id: "AU-B-27", file: "KobBid", run: { [T_AU_B]: ["NAU-B25"] }, note: "cancel: the maker's signature", edits: [del("        require(checkSig(s, maker));\n")] },
  { id: "AU-B-28", file: "KobBid", run: { [T_AK]: ["NC10","NC10b"], [T_TCE]: ["NC3b","NC5"] }, note: "refund only once due: min(expiryDaa, 90 days idle, IOC / FOK kill)", edits: [del("        require(tx.daa >= idleEnd);\n")] },
  { id: "AU-B-29", file: "KobBid", run: { [T_AU_B]: ["NAU-B19"] }, note: "refund: the bid is the only input of its covenant id", edits: [rep("        require(tx.daa >= idleEnd);\n        byte[32] selfId = OpInputCovenantId(self);\n        require(OpCovInputCount(selfId) == 1);\n", "        require(tx.daa >= idleEnd);\n        byte[32] selfId = OpInputCovenantId(self);\n")] },
  { id: "AU-B-30", file: "KobBid", run: { [T_STRAY]: ["NS6"], [M_END]: ["NR11"] }, note: "refund: no token input (strays owned by the id stay put)", edits: [del("            require(OpCovInputCount(tokenCovId) == 0);  // strays owned by this id stay put\n")] },
  { id: "AU-B-31", file: "KobBid", run: { [T_AU_B]: ["NAU-B21"] }, note: "refund: no output bound to the bid's id", edits: [rep("        }\n        require(OpCovOutputCount(selfId) == 0);\n", "        }\n")] },
  { id: "AU-B-32", file: "KobBid", run: { [T_TCE]: ["NC7"], [T_AU_B]: ["NAU-B22"] }, note: "refund: output i pays P2PK(maker)", edits: [del("        require(tx.outputs[self].scriptPubKey == byte[](new ScriptPubKeyP2PK(maker)));\n")] },
  { id: "AU-B-33", file: "KobBid", run: { [T_AU_B]: ["NAU-B23"] }, note: "refund: the maker gets the escrow minus at most refundTip", edits: [del("        require(tx.outputs[self].value + refundTip >= tx.inputs[self].value);\n")] },
  // ---- KobCondAsk
  { id: "AU-CA-1", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA03"] }, note: "tplRs: the custody input is the P2SH of the holder script it pushes (a planted UTXO of the token covenant id)", edits: [rep("    function tplRs(int idx, int pre, int stLen, int suf, byte[32] tpl) : byte[] {\n        int size = pre + stLen + suf;\n        int base = OpTxInputScriptSigLen(idx) - size;\n        byte[] rs = OpTxInputScriptSigSubstr(idx, base, base + size);\n        require(tx.inputs[idx].scriptPubKey == byte[](new ScriptPubKeyP2SHFromRedeemScript(rs)));\n", "    function tplRs(int idx, int pre, int stLen, int suf, byte[32] tpl) : byte[] {\n        int size = pre + stLen + suf;\n        int base = OpTxInputScriptSigLen(idx) - size;\n        byte[] rs = OpTxInputScriptSigSubstr(idx, base, base + size);\n")] },
  { id: "AU-CA-2", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA04"] }, note: "tplRs: the custody's template is the token's (a planted P2SH of a look-alike template)", edits: [rep("    function tplRs(int idx, int pre, int stLen, int suf, byte[32] tpl) : byte[] {\n        int size = pre + stLen + suf;\n        int base = OpTxInputScriptSigLen(idx) - size;\n        byte[] rs = OpTxInputScriptSigSubstr(idx, base, base + size);\n        require(tx.inputs[idx].scriptPubKey == byte[](new ScriptPubKeyP2SHFromRedeemScript(rs)));\n        require(blake3(byte[](pre as byte[8]) + rs.slice(0, pre) + byte[](suf as byte[8]) + rs.slice(pre + stLen, size)) == tpl);\n", "    function tplRs(int idx, int pre, int stLen, int suf, byte[32] tpl) : byte[] {\n        int size = pre + stLen + suf;\n        int base = OpTxInputScriptSigLen(idx) - size;\n        byte[] rs = OpTxInputScriptSigSubstr(idx, base, base + size);\n        require(tx.inputs[idx].scriptPubKey == byte[](new ScriptPubKeyP2SHFromRedeemScript(rs)));\n")] },
  { id: "AU-CA-3", file: "KobCondAsk", run: { [T_ARM]: ["NTU18"], [`${T_ARM}_3x3`]: ["NTU18"], [T_SET]: ["NTA18"], [`${T_SET}_3x3`]: ["NTA18"], [T_TRL]: ["NTT18"], [`${T_TRL}_3x3`]: ["NTT18"] }, note: "tplState (evidence and its custody): the input is the P2SH of the redeem script read (a non-P2SH evidence input)", edits: [rep("    function tplState(int idx, int pre, int stLen, int suf, byte[32] tpl) : byte[] {\n        int size = pre + stLen + suf;\n        int base = OpTxInputScriptSigLen(idx) - size;\n        byte[] rs = OpTxInputScriptSigSubstr(idx, base, base + size);\n        require(tx.inputs[idx].scriptPubKey == byte[](new ScriptPubKeyP2SHFromRedeemScript(rs)));\n", "    function tplState(int idx, int pre, int stLen, int suf, byte[32] tpl) : byte[] {\n        int size = pre + stLen + suf;\n        int base = OpTxInputScriptSigLen(idx) - size;\n        byte[] rs = OpTxInputScriptSigSubstr(idx, base, base + size);\n")] },
  { id: "AU-CA-4", file: "KobCondAsk", run: { [T_TM]: ["NT6"], [T_ARM]: ["NTU17"], [`${T_ARM}_3x3`]: ["NTU17"], [T_SET]: ["NTA17"], [`${T_SET}_3x3`]: ["NTA17"], [T_TRL]: ["NTT17"], [`${T_TRL}_3x3`]: ["NTT17"] }, note: "tplState (evidence and its custody): the template hash (a look-alike evidence order)", edits: [rep("    function tplState(int idx, int pre, int stLen, int suf, byte[32] tpl) : byte[] {\n        int size = pre + stLen + suf;\n        int base = OpTxInputScriptSigLen(idx) - size;\n        byte[] rs = OpTxInputScriptSigSubstr(idx, base, base + size);\n        require(tx.inputs[idx].scriptPubKey == byte[](new ScriptPubKeyP2SHFromRedeemScript(rs)));\n        require(blake3(byte[](pre as byte[8]) + rs.slice(0, pre) + byte[](suf as byte[8]) + rs.slice(pre + stLen, size)) == tpl);\n", "    function tplState(int idx, int pre, int stLen, int suf, byte[32] tpl) : byte[] {\n        int size = pre + stLen + suf;\n        int base = OpTxInputScriptSigLen(idx) - size;\n        byte[] rs = OpTxInputScriptSigSubstr(idx, base, base + size);\n        require(tx.inputs[idx].scriptPubKey == byte[](new ScriptPubKeyP2SHFromRedeemScript(rs)));\n")] },
  { id: "AU-CA-5", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA01"] }, note: "settle: the order is the only input of its covenant id (a sibling UTXO of the id)", edits: [rep("        int n = int(nb);\n        int self = this.activeInputIndex;\n        byte[32] selfId = OpInputCovenantId(self);\n        require(OpCovInputCount(selfId) == 1);\n", "        int n = int(nb);\n        int self = this.activeInputIndex;\n        byte[32] selfId = OpInputCovenantId(self);\n")] },
  { id: "AU-CA-6", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA02"] }, note: "the custody carries the token covenant id (not another token of the same program owned by the order)", edits: [del("        require(OpInputCovenantId(tokenIn) == tokenCovId);\n")] },
  { id: "AU-CA-7", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA05"] }, note: "the custody is owned by this order's covenant id", edits: [del("        require(byte[32](tin.slice(10, 42)) == selfId);\n")] },
  { id: "AU-CA-8", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA06"] }, note: "the custody has owner scheme covenant id and borrowing disabled with a zero guard (0x040100 and 32 zero bytes)", edits: [del("        require(tin.slice(43, 79) == byte[](0x04010020) + byte[](0 as byte[8]) + byte[](0 as byte[8]) + byte[](0 as byte[8]) + byte[](0 as byte[8])); // row 2: scheme 4, borrowing off, zero guard\n")] },
  { id: "AU-CA-9", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA07"] }, note: "the custody carries the order's extension commitment", edits: [del("        require(byte[32](tin.slice(80, 112)) == extensionCommitment);\n")] },
  { id: "AU-CA-10", file: "KobCondAsk", run: { [T_STRAY]: ["NS7b"] }, note: "the custody holds exactly amountLeft (a dust UTXO of the id cannot stand in for it)", edits: [del("        require(tinAmount == amountLeft);\n")] },
  { id: "AU-CA-11", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA08"] }, note: "refund only from min(expiryDaa, 90 days idle)", edits: [del("            require(tx.daa >= idleEnd);\n")] },
  { id: "AU-CA-12", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA09"] }, note: "a refund leaves no output bound to the order's id", edits: [rep("            require(refundTip >= 0);\n            require(OpCovOutputCount(selfId) == 0);\n", "            require(refundTip >= 0);\n")] },
  { id: "AU-CA-13", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA10"] }, note: "refund: the maker gets the carriers minus at most refundTip", edits: [del("            require(tx.outputs[self].value + refundTip >= carriers);\n")] },
  { id: "AU-CA-14", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA11"] }, note: "no fill before activeFrom", edits: [del("            require(tx.daa >= activeFrom);\n")] },
  { id: "AU-CA-15", file: "KobCondAsk", hold: { [T_AU_CA]: ["NAU-CA19"] }, note: "fill n > 0 (NAU-CA19, n = -1, is also refused by n >= minFill || n == amountLeft; AU-CA-15x removes both)", edits: [del("            require(n > 0);\n")] },
  { id: "AU-CA-15x", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA19"] }, note: "n > 0 and the minFill rule removed together: a fill of n = -1 (the taker adds a unit, the maker is paid nothing)", edits: [del("            require(n > 0);\n"), del("            require(n >= minFill || n == amountLeft);\n")] },
  { id: "AU-CA-16", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA12"] }, note: "scale > 0 (hostile field: a negative scale sells for nothing)", edits: [del("            require(scale > 0);\n")] },
  { id: "AU-CA-17", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA13"] }, note: "tip >= 0 (hostile field)", edits: [del("            require(tip >= 0);\n")] },
  { id: "AU-CA-18", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA22"] }, note: "n <= amountLeft (a fill claiming more than the custody holds)", edits: [del("            require(n <= amountLeft);\n")] },
  { id: "AU-CA-19", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA23"] }, note: "the TP leg needs tpPrice > 0 (a stop-only order would sell on the TP leg for nothing)", edits: [del("                require(tpPrice > 0);\n")] },
  { id: "AU-CA-20", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA24"] }, note: "leg is 0 or 1", edits: [del("                require(leg == 1);\n")] },
  { id: "AU-CA-21", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA25"] }, note: "the stop leg needs stopPrice > 0", edits: [del("                require(stopPrice > 0);\n")] },
  { id: "AU-CA-22", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA26"] }, note: "slipBps >= 0 (hostile field)", edits: [del("                require(slipBps >= 0);\n")] },
  { id: "AU-CA-23", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA27"] }, note: "slipBps <= 10000 (hostile field: a band wider than the stop price; outside an auction the leg price would also go negative)", edits: [del("                require(slipBps <= 10000);\n")] },
  { id: "AU-CA-24", file: "KobCondAsk", run: { [T_LC]: ["NA2"] }, note: "stop auction: tx.daa >= t (CLTV proves the auction time)", edits: [del("                        require(tx.daa >= t);\n")] },
  { id: "AU-CA-25", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA28"] }, note: "stopPrice <= MAX_STOP (the band product must fit; with slipBps 0 an oversized stop would sell)", edits: [del("                require(stopPrice <= MAX_STOP);\n")] },
  { id: "AU-CA-26", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA17"] }, note: "positional payout: output i pays P2PK(maker)", edits: [del("            require(tx.outputs[self].scriptPubKey == byte[](new ScriptPubKeyP2PK(maker)));\n")] },
  { id: "AU-CA-27", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA14"] }, note: "rest: exactly one output bound to the order's id", edits: [del("                require(OpCovOutputCount(selfId) == 1);\n")] },
  { id: "AU-CA-28", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA15"] }, note: "rest: the continuation is this script with the spliced windows (not a repriced order)", edits: [del("                require(tx.outputs[selfOut].scriptPubKey == contSpk(stopPrice, newArmed, amountLeft - n));\n")] },
  { id: "AU-CA-29", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA29"] }, note: "rest: the continuation keeps the order's carrier", edits: [del("                require(tx.outputs[selfOut].value >= tx.inputs[self].value);\n")] },
  { id: "AU-CA-30", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA16"] }, note: "rest: the rest custody keeps its carrier", edits: [del("                require(tx.outputs[tokOut].value >= tx.inputs[tokenIn].value);\n")] },
  { id: "AU-CA-31", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA18"] }, note: "sold out: no output bound to the order's id", edits: [del("                require(OpCovOutputCount(selfId) == 0);\n")] },
  { id: "AU-CA-32", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA31"] }, note: "re-arming sell-out: the maker gets the profit (all-in minus the budget)", edits: [del("                    require(tx.outputs[self].value >= allIn);\n")] },
  { id: "AU-CA-33", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA20"] }, note: "sold out: the maker gets the all-in proceeds plus both carriers", edits: [del("                    require(tx.outputs[self].value >= allIn + carriers);\n")] },
  { id: "AU-CA-34", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA30"] }, note: "the one token output (rest, refund) is pinned (template, amount, owner)", edits: [del("            require(tx.outputs[outIdx].scriptPubKey == byte[](new ScriptPubKeyP2SHFromRedeemScript(\n                trs.slice(0, tplPrefixLen) + byte[](0x08) + byte[](outAmount as byte[8]) + byte[](0x20) + byte[](outOwner)\n                    + byte[](0x01) + byte[](outScheme) + byte[](0x010020) + tin.slice(47, 79) + byte[](0x20) + tin.slice(80, 112)\n                    + trs.slice(tplPrefixLen + 112, trs.length)\n            )));\n")] },
  { id: "AU-CA-35", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA21"] }, note: "the pinned token output is bound to the token covenant", edits: [del("            require(OpOutputCovenantId(outIdx) == tokenCovId);\n")] },
  { id: "AU-CA-36", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA32"] }, note: "update: the order is the only input of its covenant id", edits: [rep("    entry update(int ev, int tk) {\n        // Row 1: native lane only (KIP-21 user lanes are refused), for every entry.\n        require(OpTxSubnetId() == byte[20](byte[](0 as byte[8]) + byte[](0 as byte[8]) + byte[](0 as byte[4])));\n        int self = this.activeInputIndex;\n        byte[32] selfId = OpInputCovenantId(self);\n        require(OpCovInputCount(selfId) == 1);\n", "    entry update(int ev, int tk) {\n        // Row 1: native lane only (KIP-21 user lanes are refused), for every entry.\n        require(OpTxSubnetId() == byte[20](byte[](0 as byte[8]) + byte[](0 as byte[8]) + byte[](0 as byte[4])));\n        int self = this.activeInputIndex;\n        byte[32] selfId = OpInputCovenantId(self);\n")] },
  { id: "AU-CA-37", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA33"] }, note: "update: stopPrice > 0 (an order without a stop leg is never armed or trailed)", edits: [rep("        require(armed == 0);\n        require(stopPrice > 0);\n", "        require(armed == 0);\n")] },
  { id: "AU-CA-38", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA34"] }, note: "update: not before activeFrom", edits: [rep("        require(keeperTip >= 0);\n        require(tx.daa >= activeFrom);\n", "        require(keeperTip >= 0);\n")] },
  { id: "AU-CA-39", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA35"] }, note: "update: exactly one output bound to the order's id", edits: [rep("        }\n        require(OpCovOutputCount(selfId) == 1);\n", "        }\n")] },
  { id: "AU-CA-40", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA36"] }, note: "update: the continuation changes only stopPrice / armed as the evidence justifies", edits: [del("        require(tx.outputs[selfOut].scriptPubKey == contSpk(newStop, newArmed, amountLeft));\n")] },
  { id: "AU-CA-41", file: "KobCondAsk", run: { [T_LC]: ["NK1"] }, note: "update: the keeper takes at most keeperTip", edits: [del("        require(tx.outputs[selfOut].value >= tx.inputs[self].value - keeperTip);\n")] },
  { id: "AU-CA-42", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA37"] }, note: "cancel: SIGHASH_ALL only", edits: [del("        require(sb[64] == SIGHASH_ALL);\n")] },
  { id: "AU-CA-43", file: "KobCondAsk", run: { [T_AU_CA]: ["NAU-CA38"] }, note: "cancel: the maker's signature", edits: [del("        require(checkSig(s, maker));\n")] },
  // ---- KobIfdBid
  { id: "AU-IB-1", file: "KobIfdBid", run: { [T_IF]: ["NTI18"], [`${T_IF}_3x3`]: ["NTI18"], [T_IA]: ["NTJ18"], [`${T_IA}_3x3`]: ["NTJ18"] }, note: "tplState (evidence bid, merge exit): the input is the P2SH of the redeem script read", edits: [del("        require(tx.inputs[idx].scriptPubKey == byte[](new ScriptPubKeyP2SHFromRedeemScript(rs)));\n")] },
  { id: "AU-IB-2", file: "KobIfdBid", run: { [T_IF]: ["NTI17"], [`${T_IF}_3x3`]: ["NTI17"], [T_IA]: ["NTJ17"], [`${T_IA}_3x3`]: ["NTJ17"] }, note: "tplState (evidence bid, merge exit): the template hash", edits: [del("        require(blake3(byte[](pre as byte[8]) + rs.slice(0, pre) + byte[](suf as byte[8]) + rs.slice(pre + stLen, size)) == tpl);\n")] },
  { id: "AU-IB-3", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB30"] }, inputOnly: ["NAU-IB30"], note: "noStrays bound: at most MAX_TOK_IN = 8 token inputs (a 9th is not scanned; the KCC-20 program refuses a 9th input on its own, so only the entry flips)", edits: [del("        require(cnt <= MAX_TOK_IN);\n")] },
  { id: "AU-IB-S0", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IBS0"] }, note: "noStrays scan slot 0: a stray of the entry at token slot 0 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x0, e0, e0 + 32)) != me);", 'require(true);')] },
  { id: "AU-IB-S1", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IBS1"] }, note: "noStrays scan slot 1: a stray of the entry at token slot 1 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x1, e1, e1 + 32)) != me);", 'require(true);')] },
  { id: "AU-IB-S2", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IBS2"] }, note: "noStrays scan slot 2: a stray of the entry at token slot 2 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x2, e2, e2 + 32)) != me);", 'require(true);')] },
  { id: "AU-IB-S3", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IBS3"] }, note: "noStrays scan slot 3: a stray of the entry at token slot 3 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x3, e3, e3 + 32)) != me);", 'require(true);')] },
  { id: "AU-IB-S4", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IBS4"] }, note: "noStrays scan slot 4: a stray of the entry at token slot 4 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x4, e4, e4 + 32)) != me);", 'require(true);')] },
  { id: "AU-IB-S5", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IBS5"] }, note: "noStrays scan slot 5: a stray of the entry at token slot 5 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x5, e5, e5 + 32)) != me);", 'require(true);')] },
  { id: "AU-IB-S6", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IBS6"] }, note: "noStrays scan slot 6: a stray of the entry at token slot 6 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x6, e6, e6 + 32)) != me);", 'require(true);')] },
  { id: "AU-IB-S7", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IBS7"] }, note: "noStrays scan slot 7: a stray of the entry at token slot 7 rides to the taker", edits: [rep("require(byte[32](OpTxInputScriptSigSubstr(x7, e7, e7 + 32)) != me);", 'require(true);')] },
  { id: "AU-IB-4", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB01"] }, note: "fill / merge: the entry is the only input of its covenant id", edits: [rep("        int n = int(nb);\n        int self = this.activeInputIndex;\n        byte[32] selfId = OpInputCovenantId(self);\n        require(OpCovInputCount(selfId) == 1);\n", "        int n = int(nb);\n        int self = this.activeInputIndex;\n        byte[32] selfId = OpInputCovenantId(self);\n")] },
  { id: "AU-IB-5", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB02"] }, note: "scale > 0 (hostile field)", edits: [del("        require(scale > 0);\n")] },
  { id: "AU-IB-6", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB03"] }, note: "tip >= 0 (hostile field)", edits: [del("        require(tip >= 0);\n")] },
  { id: "AU-IB-7", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB04"] }, note: "merge: the exit terms [189..244) (slipBps .. minRestDaa) are the committed exitState", edits: [del("            require(x.slice(189, 244) == st.slice(189, 244));\n")] },
  { id: "AU-IB-8", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB05"] }, note: "merge: the exit terms [252..271) (bandDaa, keeperTip) are the committed exitState", edits: [del("            require(x.slice(252, 271) == st.slice(252, 271));\n")] },
  { id: "AU-IB-9", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB06"] }, note: "merge: the exit's extension commitment is the entry's", edits: [del("            require(x.slice(330, 363) == byte[](0x20) + extensionCommitment);\n")] },
  { id: "AU-IB-10", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB07"] }, note: "no fill before activeFrom", edits: [del("            require(tx.daa >= activeFrom);\n")] },
  { id: "AU-IB-11", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB08"] }, note: "fill n > 0 (a zero fill of an empty repeating entry would book an empty exit and move carriers out of the escrow)", edits: [del("            require(n > 0);\n")] },
  { id: "AU-IB-12", file: "KobIfdBid", run: { [T_OI]: ["NI10"] }, note: "n <= amountLeft", edits: [del("            require(n <= amountLeft);\n")] },
  { id: "AU-IB-13", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB09"] }, note: "deliveryCarrier >= 0 (hostile field)", edits: [del("            require(deliveryCarrier >= 0);\n")] },
  { id: "AU-IB-14", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB10"] }, note: "exitCarrier >= 0 (hostile field)", edits: [del("            require(exitCarrier >= 0);\n")] },
  { id: "AU-IB-15", file: "KobIfdBid", run: { [T_IFD]: ["NI19"] }, note: "stop entry: entryStop <= price", edits: [del("                require(entryStop <= price);\n")] },
  { id: "AU-IB-16", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB31"] }, note: "stop auction: tx.daa >= t (CLTV)", edits: [del("                        require(tx.daa >= t);\n")] },
  { id: "AU-IB-17", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB32"] }, note: "stop auction: t >= origin", edits: [del("                        require(t >= newArmed);\n")] },
  { id: "AU-IB-18", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB33"] }, note: "repeat: a fill that is not booked leaves fewer re-arms than one minimum fill", edits: [del("                require(rptAmount <= 1 || rptAmount - 1 < minFill);\n")] },
  { id: "AU-IB-19", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB34"] }, hold: { [T_OI]: ["NI4"] }, note: "the exit is built from the KobCondAsk template (cPre / cSuf hash): a look-alike template around the committed state would make the exit and its tokens anyone-can-spend (NI4, the KobAsk template beside a KobCondAsk output, is also refused by the exit script equality)", edits: [del("            require(blake3(byte[](cPre.length as byte[8]) + cPre + byte[](cSuf.length as byte[8]) + cSuf) == COND_TPL);\n")] },
  { id: "AU-IB-20", file: "KobIfdBid", hold: { [T_OI]: ["NI2","NI12"] }, note: "output exitOut is the committed exit (defence in depth: the exit covenant id is derived from exitSpk, so a tampered exit output also fails the genesis id check; AU-IB-20x removes both)", edits: [del("            require(tx.outputs[exitOut].scriptPubKey == exitSpk);\n")] },
  { id: "AU-IB-21", file: "KobIfdBid", run: { [T_OI]: ["NI6","NI8"] }, hold: { [T_OI]: ["NI7"] }, note: "the exit's covenant id is a fresh genesis of this entry's outpoint (NI7, the entry's own id, is also refused by the continuation count)", edits: [del("            require(exitId == blake2bWithKey(\n                byte[](OpOutpointTxId(self)) + byte[](OpOutpointIndex(self) as byte[4]) + byte[](0x0100000000000000)\n                    + byte[](exitOut as byte[4]) + byte[](tx.outputs[exitOut].value as byte[8])\n                    + exitSpk.slice(0, 2) + byte[](0x2300000000000000) + exitSpk.slice(2, 37),\n                byte[](\"CovenantID\")\n            ));\n")] },
  { id: "AU-IB-20x", file: "KobIfdBid", run: { [T_OI]: ["NI2"] }, note: "the exit script equality and the genesis id check removed together: a tampered exit (stop leg removed) is accepted", edits: [del("            require(tx.outputs[exitOut].scriptPubKey == exitSpk);\n"), del("            require(exitId == blake2bWithKey(\n                byte[](OpOutpointTxId(self)) + byte[](OpOutpointIndex(self) as byte[4]) + byte[](0x0100000000000000)\n                    + byte[](exitOut as byte[4]) + byte[](tx.outputs[exitOut].value as byte[8])\n                    + exitSpk.slice(0, 2) + byte[](0x2300000000000000) + exitSpk.slice(2, 37),\n                byte[](\"CovenantID\")\n            ));\n")] },
  { id: "AU-IB-22", file: "KobIfdBid", run: { [T_OI]: ["NI5c"] }, note: "partial fill: the exit carries exitCarrier", edits: [del("                require(tx.outputs[exitOut].value >= exitCarrier);\n")] },
  { id: "AU-IB-23", file: "KobIfdBid", run: { [T_OI]: ["NI5"] }, note: "final fill: the exit gets everything left", edits: [del("                require(tx.outputs[exitOut].value >= left);\n")] },
  { id: "AU-IB-24", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB12"] }, note: "the delivery template is read from a token input of this token (bytes also hash-pinned; pins the source)", edits: [del("            require(OpInputCovenantId(tokenTplIn) == tokenCovId);\n")] },
  { id: "AU-IB-25", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB13"] }, note: "the delivery template's hash is the token's (a planted look-alike would give the exit an anyone-can-spend fake)", edits: [del("            require(blake3(byte[](tplPrefixLen as byte[8]) + tpre + byte[](tplSuffixLen as byte[8]) + tsuf) == tokenTplHash);\n")] },
  { id: "AU-IB-26", file: "KobIfdBid", run: { [T_OI]: ["NI3"] }, note: "positional delivery: output i holds n base units owned by the exit's covenant id", edits: [del("            require(tx.outputs[self].scriptPubKey == byte[](new ScriptPubKeyP2SHFromRedeemScript(\n                tpre + byte[](0x08) + byte[](nb) + byte[](0x20) + byte[](exitId)\n                    + byte[](0x0104010020) + byte[](0 as byte[8]) + byte[](0 as byte[8]) + byte[](0 as byte[8]) + byte[](0 as byte[8])\n                    + byte[](0x20) + extensionCommitment + tsuf\n            )));\n")] },
  { id: "AU-IB-27", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB14"] }, note: "the delivery is bound to the token covenant", edits: [del("            require(OpOutputCovenantId(self) == tokenCovId);\n")] },
  { id: "AU-IB-28", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB15"] }, note: "the delivery carries deliveryCarrier", edits: [del("            require(tx.outputs[self].value >= deliveryCarrier);\n")] },
  { id: "AU-IB-29", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB35"] }, note: "continuation: exactly one output bound to the entry's id", edits: [del("            require(OpCovOutputCount(selfId) == 1);\n")] },
  { id: "AU-IB-30", file: "KobIfdBid", run: { [T_OI]: ["NI5b"] }, note: "continuation: the escrow floor", edits: [del("            require(tx.outputs[c].value >= floor);\n")] },
  { id: "AU-IB-31", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB16"] }, note: "final fill: no output bound to the entry's id", edits: [del("            require(OpCovOutputCount(selfId) == 0);\n")] },
  { id: "AU-IB-32", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB17"] }, note: "update: the entry is the only input of its covenant id", edits: [rep("    entry update(int ev) {\n        // Row 1: native lane only (KIP-21 user lanes are refused), for every entry.\n        require(OpTxSubnetId() == byte[20](byte[](0 as byte[8]) + byte[](0 as byte[8]) + byte[](0 as byte[4])));\n        int self = this.activeInputIndex;\n        byte[32] selfId = OpInputCovenantId(self);\n        require(OpCovInputCount(selfId) == 1);\n", "    entry update(int ev) {\n        // Row 1: native lane only (KIP-21 user lanes are refused), for every entry.\n        require(OpTxSubnetId() == byte[20](byte[](0 as byte[8]) + byte[](0 as byte[8]) + byte[](0 as byte[4])));\n        int self = this.activeInputIndex;\n        byte[32] selfId = OpInputCovenantId(self);\n")] },
  { id: "AU-IB-33", file: "KobIfdBid", run: { [T_IFD]: ["NI20"] }, note: "update: only a stop entry is armed", edits: [del("        require(entryStop > 0);\n")] },
  { id: "AU-IB-34", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB18"] }, note: "update: only an unarmed entry is armed (an armed auction would restart)", edits: [del("        require(armed == 0);\n")] },
  { id: "AU-IB-35", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB19"] }, note: "update: keeperTip >= 0 (hostile field)", edits: [del("        require(keeperTip >= 0);\n")] },
  { id: "AU-IB-36", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB20"] }, note: "update: not before activeFrom", edits: [rep("        require(keeperTip >= 0);\n        require(tx.daa >= activeFrom);\n", "        require(keeperTip >= 0);\n")] },
  { id: "AU-IB-37", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB21"] }, note: "update: exactly one output bound to the entry's id", edits: [rep("        require(touchBid(ev) >= entryStop);\n        require(OpCovOutputCount(selfId) == 1);\n", "        require(touchBid(ev) >= entryStop);\n")] },
  { id: "AU-IB-38", file: "KobIfdBid", run: { [T_IFD]: ["NI23"] }, note: "update: the continuation changes only armed", edits: [del("        require(tx.outputs[c].scriptPubKey == contSpk(amountLeft, 1, rptAmount));\n")] },
  { id: "AU-IB-39", file: "KobIfdBid", run: { [T_IFD]: ["NI21"] }, note: "update: the keeper takes at most keeperTip", edits: [del("        require(tx.outputs[c].value >= tx.inputs[self].value - keeperTip);\n")] },
  { id: "AU-IB-40", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB22"] }, note: "cancel: SIGHASH_ALL only", edits: [del("        require(sb[64] == SIGHASH_ALL);\n")] },
  { id: "AU-IB-41", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB23"] }, note: "cancel: the maker's signature", edits: [del("        require(checkSig(s, maker));\n")] },
  { id: "AU-IB-42", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB24"] }, note: "refund only from min(expiryDaa, 90 days idle)", edits: [del("        require(tx.daa >= idleEnd);\n")] },
  { id: "AU-IB-43", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB25"] }, note: "refund: the entry is the only input of its covenant id", edits: [rep("        require(tx.daa >= idleEnd);\n        byte[32] selfId = OpInputCovenantId(self);\n        require(OpCovInputCount(selfId) == 1);\n", "        require(tx.daa >= idleEnd);\n        byte[32] selfId = OpInputCovenantId(self);\n")] },
  { id: "AU-IB-44", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB26"] }, note: "refund: no token input", edits: [del("        require(OpCovInputCount(tokenCovId) == 0);\n")] },
  { id: "AU-IB-45", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB27"] }, note: "refund: no output bound to the entry's id", edits: [rep("        require(OpCovInputCount(tokenCovId) == 0);\n        require(OpCovOutputCount(selfId) == 0);\n", "        require(OpCovInputCount(tokenCovId) == 0);\n")] },
  { id: "AU-IB-46", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB28"] }, note: "refund: output i pays P2PK(maker)", edits: [del("        require(tx.outputs[self].scriptPubKey == byte[](new ScriptPubKeyP2PK(maker)));\n")] },
  { id: "AU-IB-47", file: "KobIfdBid", run: { [T_AU_IB]: ["NAU-IB29"] }, note: "refund: the maker gets the escrow minus at most refundTip", edits: [del("        require(tx.outputs[self].value + refundTip >= tx.inputs[self].value);\n")] },
  // ---- KobBid terminal fill: the maker's refund output
  // The checks are refundTo and the REFUND_MIN branch. The scenarios are the BR* ones of
  // v3_bid_refund.
  { id: "BR-B-spk", file: "KobBid", run: { [T_BR]: ["BR21","BR22","BR23"] }, note: "refundTo: the named output pays P2PK(maker), the destination of refund() (a redirected refund, to another key, an OpTrue or a P2SH)", edits: [del("        require(tx.outputs[r].scriptPubKey == byte[](new ScriptPubKeyP2PK(maker)));\n")] },
  { id: "BR-B-value", file: "KobBid", run: { [T_BR]: ["BR24","BR63"], [T_AK]: ["NM4"], [T_RND]: ["V3B03b"] }, note: "refundTo: the named output holds at least the remainder (256 sompi short, with the right tag)", edits: [del("        require(tx.outputs[r].value >= rem);\n")] },
  { id: "BR-B-alias", file: "KobBid", run: { [T_BR]: ["BR37","BR38"] }, note: "refundTo aliasing guard: the slot is not the positional output of another order / router input (an ask of the same maker paying its proceeds there, any other covenant input)", edits: [del("            require(ci == tokenCovId || ci == ZERO32);\n")] },
  { id: "BR-B-tag", file: "KobBid", run: { [T_BR]: ["BR32","BR60","BR62"] }, note: "refundTo: the value is the input index modulo REFUND_TAG: without it two bids of one maker share one output", edits: [del("        require(tx.outputs[r].value % REFUND_TAG == self);\n")] },
  { id: "BR-B-carrier", file: "KobBid", run: { [T_BR]: ["BR26"], [M_NEG]: ["NC18"] }, note: "terminal fill with a refund: the delivery still carries deliveryCarrier", edits: [del("                require(tx.outputs[self].value >= haveKas + onDelivery);\n")] },
  { id: "BR-B-branch", file: "KobBid", run: { [T_BR]: ["BR25","BR27","BR28"] }, note: "the branch condition flipped (rem < REFUND_MIN): a remainder of REFUND_MIN or more rides on the delivery again, one below it needs the refund layout", edits: [rep("if (rem >= REFUND_MIN) {", "if (rem < REFUND_MIN) {")] },
  { id: "BR-B-above", file: "KobBid", run: { [T_BR]: ["BR27"] }, note: "the boundary moved up (rem > REFUND_MIN): a remainder of exactly REFUND_MIN rides on the delivery", edits: [rep("if (rem >= REFUND_MIN) {", "if (rem > REFUND_MIN) {")] },
  { id: "BR-B-below", file: "KobBid", run: { [T_BR]: ["BR28"] }, note: "the boundary moved down (rem >= REFUND_MIN - 1): a remainder of REFUND_MIN - 1 sompi is split off to the maker and the delivery keeps only the carrier", edits: [rep("if (rem >= REFUND_MIN) {", "if (rem >= REFUND_MIN - 1) {")] },
  // ---- KobBid delivery modes (docs/design/bid-delivery-spec.md sections 4, 5)
  // The scenarios are in kob_bid_modes_tests.
  { id: "DM-1", file: "KobBid", run: { [M_NEG]: ["NS05"] }, note: "fill: bought >= 0 (hostile field: a mode-1 order with bought -5 delivers a custody of n - 5, the seller keeps 5)", edits: [del("        require(bought >= 0);\n")] },
  { id: "DM-2", file: "KobBid", run: { [M_STRAY]: ["NG02","NG03","NG04","NG05"] }, note: "stray guard: only a mode-1 order holding a custody (bought > 0) excludes tokIn from the scan; otherwise a stray of the id named as tokIn rides to the seller", edits: [rep("        if (bought > 0) { cust = tokIn; }\n", "        cust = tokIn;\n")] },
  { id: "DM-3", file: "KobBid", run: { [M_NEG]: ["NS02"] }, note: "mode >= 0 (hostile field: mode -1 would fill as mode 0)", edits: [del("        require(mode >= 0);\n")] },
  { id: "DM-4", file: "KobBid", run: { [M_NEG]: ["NS01"] }, note: "mode <= 2 (hostile field: mode 3 would fill as mode 0)", edits: [del("        require(mode <= 2);\n")] },
  { id: "DM-5", file: "KobBid", run: { [M_NEG]: ["NS03","NS04"] }, note: "modes 0 and 2 require bought == 0 (a mode-0 / mode-2 order with bought 5 would carry a dead field)", edits: [del("            require(bought == 0);\n")] },
  { id: "DM-6", file: "KobBid", run: { [M_NEG]: ["NS06","NS07"] }, note: "mode 2 forms 1 and 2: recvThreshold > 0 (a receive UTXO of threshold 0 can be churned for free; a top-up into any threshold)", edits: [del("                require(recvThreshold > 0);\n")] },
  { id: "DM-7", file: "KobBid", run: { [M_NEG]: ["NS08"] }, note: "mode 2: topupTip <= deliveryCarrier (the filler of a top-up takes more than the carrier it saves)", edits: [del("                require(topupTip <= deliveryCarrier);\n")] },
  { id: "DM-8", file: "KobBid", run: { [M_NEG]: ["NF01","NF02"] }, note: "mode 2: form is 0, 1 or 2 (form 3 / -1 would fill as a top-up)", edits: [del("                    require(form == 2);\n")] },
  { id: "DM-9", file: "KobBid", hold: { [M_NEG]: ["NT10"] }, note: "top-up: the receive UTXO is the P2SH of the script its state is read from. Defence in depth since DLV-07: the non-P2SH look-alike of 0 units (NT10, KCC20Ref only) authorises no output, so the successor check OpAuthOutputIdx(tokIn, 0) == self refuses it too; DM-9x removes both", edits: [del("                    require(tx.inputs[tokIn].scriptPubKey == byte[](new ScriptPubKeyP2SHFromRedeemScript(trs)));\n")] },
  { id: "DM-9x", file: "KobBid", run: { [M_NEG]: ["NT10"] }, note: "top-up: the P2SH check and the successor check removed: a non-P2SH look-alike of 0 units while the real 1,000 lead, the seller keeps 1,000 of the maker's (KCC20Ref only)", edits: [del("                    require(OpAuthOutputIdx(tokIn, 0) == self);\n                    require(tx.inputs[tokIn].scriptPubKey == byte[](new ScriptPubKeyP2SHFromRedeemScript(trs)));\n")] },
  { id: "DM-10", file: "KobBid", hold: { [M_NEG]: ["NT02"] }, note: "top-up: the receive UTXO's owner is the maker with schemes 0x00 / 0x01 (defence in depth: the delivery's owner is the maker and the token's borrow path keeps the owner, so another key's receive UTXO stays refused)", edits: [del("                    require(rst.slice(9, 47) == byte[](0x20) + byte[](maker) + byte[](0x0100010120));\n")] },
  { id: "DM-11", file: "KobBid", run: { [M_NEG]: ["NT03"] }, note: "top-up: the receive UTXO's threshold is at least recvThreshold (a threshold-10 UTXO is cheap to churn)", edits: [del("                    require(int(byte[8](rst.slice(47, 55))) >= recvThreshold);\n")] },
  { id: "DM-12", file: "KobBid", run: { [M_NEG]: ["NT04"] }, note: "top-up: the receive UTXO's guard is canonical (24 zero bytes after the threshold)", edits: [del("                    require(rst.slice(55, 79) == byte[](0 as byte[8]) + byte[](0 as byte[8]) + byte[](0 as byte[8]));\n")] },
  { id: "DM-13", file: "KobBid", hold: { [M_NEG]: ["NT05"] }, note: "top-up: the receive UTXO carries the order's commitment (defence in depth: the delivery is written with extensionCommitment and the token keeps the successor's)", edits: [del("                    require(rst.slice(79, 112) == byte[](0x20) + extensionCommitment);\n")] },
  { id: "DM-14", file: "KobBid", run: { [M_NEG]: ["NT11"] }, note: "top-up: the escrow releases topupTip, not the carrier", edits: [del("                    released = topupTip;\n")] },
  { id: "DM-15", file: "KobBid", run: { [M_NEG]: ["NC08"] }, note: "mode 1 with a custody: no carrier leaves the escrow", edits: [del("                released = 0;\n")] },
  { id: "DM-16", file: "KobBid", run: { [M_NEG]: ["NC16"] }, note: "mode 1 with a custody: no carrier is reserved per further fill (else a dust fill below minFill ends an order that can still buy one)", edits: [del("                resv = 0;\n")] },
  { id: "DM-17", file: "KobBid", run: { [M_NEG]: ["NC17"] }, note: "mode 1: the custody holds bought + n (else the seller keeps the bought tokens and the order restarts at n)", edits: [del("            total = bought + n;\n")] },
  { id: "DM-18", file: "KobBid", run: { [M_NEG]: ["NC07","NC12"] }, note: "mode 1: the custody's KAS stays on it (continuing and ending)", edits: [rep("                isCustody(tokIn, trs, selfId);\n                haveKas = tx.inputs[tokIn].value;\n", "                isCustody(tokIn, trs, selfId);\n")] },
  { id: "DM-19", file: "KobBid", run: { [M_NEG]: ["NC02","NC15"] }, note: "mode 1 with a custody: tokIn is the custody (isCustody), not another UTXO of the id", edits: [rep("                isCustody(tokIn, trs, selfId);\n", "")] },
  { id: "DM-20", file: "KobBid", run: { [M_NEG]: ["NC02","NC15"], [M_END]: ["NR12"] }, note: "isCustody: the custody is known by its exact state (amount == bought, owner the id, 0x04 / 0x00, zero guard, commitment): a 1-unit or borrow-enabled UTXO of the id, or a 10,000-unit stray in a refund", edits: [del("        require(rs.slice(tplPrefixLen, tplPrefixLen + 112) == byte[](0x08) + byte[](bought as byte[8]) + byte[](0x20) + byte[](me)\n            + byte[](0x0104010020) + byte[](0 as byte[8]) + byte[](0 as byte[8]) + byte[](0 as byte[8]) + byte[](0 as byte[8])\n            + byte[](0x20) + extensionCommitment);\n")] },
  { id: "DM-21", file: "KobBid", run: { [M_NEG]: ["NC03","NM04"] }, note: "mode 1 continuing: the delivery is the bought-custody (owner the id, scheme 0x04), not a UTXO of the maker", edits: [del("            if (mode == 1) {\n                outOwner = selfId;\n                mid = byte[](0x0104010020) + zg;\n            }\n")] },
  { id: "DM-22", file: "KobBid", run: { [M_NEG]: ["NF05"] }, note: "mode 2 form 1: the new receive UTXO's threshold is recvThreshold", edits: [rep("mid = byte[](0x0100010120) + byte[](recvThreshold as byte[8])", "mid = byte[](0x0100010120) + byte[](10 as byte[8])")] },
  { id: "DM-23", file: "KobBid", run: { [M_NEG]: ["NM02b","NM03b"] }, note: "forms 1 and 2 only in mode 2 (a mode-0 order whose state carries mode 2's fields stays mode 0)", edits: [rep("if (mode == 2 && form != 0) {", "if (form != 0) {")] },
  { id: "DM-24", file: "KobBid", run: { [M_NEG]: ["NC06"] }, note: "the continuation is the script with bought spliced (not the unchanged script)", edits: [rep("            require(tx.outputs[selfOut].scriptPubKey == contSpk(nextBought));", "            require(tx.outputs[selfOut].scriptPubKey == this.activeScriptPubKey);")] },
  { id: "DM-25", file: "KobBid", run: { [M_END]: ["NR01"] }, note: "refund with bought > 0 takes the custody branch (else the custody is left behind)", edits: [rep("        if (bought > 0) {\n            // The bought-custody", "        if (bought < 0) {\n            // The bought-custody")] },
  { id: "DM-26", file: "KobBid", run: { [M_END]: ["NR08"] }, note: "refund with a custody: it is the only token input (a stray of the id beside it would ride along)", edits: [del("            require(OpCovInputCount(tokenCovId) == 1);\n")] },
  { id: "DM-27", file: "KobBid", run: { [M_END]: ["NR12"] }, note: "refund: custIn is the custody (isCustody)", edits: [del("            isCustody(custIn, trs, selfId);\n")] },
  { id: "DM-28", file: "KobBid", run: { [M_END]: ["NR02","NR04","NR05","NR07"] }, note: "refund: the custody goes whole to the maker's key as one plain UTXO at custIn", edits: [del("            require(tx.outputs[custIn].scriptPubKey == byte[](new ScriptPubKeyP2SHFromRedeemScript(\n                trs.slice(0, tplPrefixLen) + byte[](0x08) + byte[](bought as byte[8]) + byte[](0x20) + byte[](maker) + byte[](0x0100010020)\n                    + byte[](0 as byte[8]) + byte[](0 as byte[8]) + byte[](0 as byte[8]) + byte[](0 as byte[8])\n                    + byte[](0x20) + extensionCommitment + trs.slice(tplPrefixLen + 112, tplPrefixLen + 112 + tplSuffixLen)\n            )));\n")] },
  { id: "DM-29", file: "KobBid", run: { [M_END]: ["NR13"] }, note: "refund: the release is bound to the token covenant (an unbound copy of the release script holds nothing)", edits: [del("            require(OpOutputCovenantId(custIn) == tokenCovId);\n")] },
  { id: "DM-30", file: "KobBid", run: { [M_END]: ["NR03"] }, note: "refund: the release keeps the custody's KAS", edits: [del("            require(tx.outputs[custIn].value >= tx.inputs[custIn].value);\n")] },
  { id: "DM-31", file: "KobBid", run: { [M_ORD]: ["NO07","NO08"] }, note: "top-up: output i is the receive UTXO's successor (DLV-07: a second bid claims the receive UTXO another bid tops up, or one bid leaves the successor to another output)", edits: [del("                    require(OpAuthOutputIdx(tokIn, 0) == self);\n")] },
  { id: "DM-32", file: "KobBid", run: { [T_TRL]: ["NTT11c"], [T_IA]: ["NTJ11c"], "kob_v2_buy_tests::v2_buy_touch_cond_arm": ["NTV11c"] }, note: "both checks against a refund that reads as a fill of n removed: refund takes no argument (H1: refund(int custIn) pushed as 8 bytes), and its signature script does not start with an 8-byte push (R11T-1). A due refund would arm or trail stops", edits: [rxDel("    entry refund() {\n", /        require\(OpTxInputScriptSigSubstr\(this\.activeInputIndex, 0, 1\) != byte\[\]\(0x08\)\);\n/), rep("    entry refund() {\n", "    entry refund(int custIn) {\n"), del("            int custIn = OpCovInputIdx(tokenCovId, 0);\n")] },
], { batteries: BATTERIES, skip: NOT_ON_3x3 });
