// KobCondPair (contracts/orders/KobCondPair.sil): the pair conditional.
//
// The conditional is a stop, stop-limit, trailing, TP leg or OCO, and the exit of KobIfdPair. This
// catalog owns every check of KobCondPair except the repeat-IFD merge / re-arm checks, which the
// cond-pair-rpt catalog owns:
// - the TP fill with and without the entry, rptUntil;
// - the budget, prefund and proceeds of a re-arm, and the sell-out;
// - the update / stop-leg "never next to the entry" rules: `OpCovInputCount(parent) == 0`,
//   `require(present == 0)`, `tx.daa >= rptUntil`, the merge argument, `n < MERGE_K`, `dOut > 0`
//   and the re-arming sell-out.
//
// The test binary is crates/kob-tests/tests/kob/kob_cond_pair_tests.rs. Scenario ids are NC..
// - The suffix a / b is the ASK / BID side.
// - The suffix sk / sr / tk is the custody S, or the bought token T, being KCC-20 / KRON.
//
// Attacks run on the two mixed program pairs (KCC20Ref_8x8 + KronToken2433, KronToken2433 +
// KCC20Ref_8x8). NC59 runs on KCC-20 / KCC-20 (see cond_pair_evidence_tk). Scenarios that edit the
// evidence order's own state also fail that order's input: `inputOnly`. The proof is the
// conditional's own input.
//
// Every `require` of KobCondPair.sil is an entry below (expect or hold), an entry of
// cond-pair-rpt, or one of the checks listed here.
//
// The unrolled noStrays scan is one function for S and T, for fill, refund and update. Its eight
// slot lines (GS0..GS7) are witnessed by a T stray at each slot (NC18t<k>, on the side whose T is
// the KCC-20 token). Its bound (GB) is witnessed by a 9th input.
//
// The repeat-IFD requires are left to cond-pair-rpt (kob_ifd_pair_tests):
// - update `OpCovInputCount(parent) == 0`;
// - `tx.daa >= rptUntil`;
// - a stop fill's `present == 0`;
// - `n < MERGE_K`;
// - the entry's 0x08 first push and its merge argument `-(i * 2^53 + n)`;
// - `dOut > 0`;
// - the re-arming sell-out's `outAmount == 0` and delivery carrier.
//
// Checks without a witness attack (not in the catalog):
// - The fixed push bytes of a custody state. Every genuine token UTXO has them.
// - Cancel `require(sb.length == 65)`. `sb[64]` of a shorter signature fails by itself, and a
//   longer one is no signature.
// - Refund `require(refundTip >= 0)`. Its only use is
//   `outputs[self].value + refundTip >= carriers`. A negative value only raises what the maker
//   must receive, because the keeper's take is bounded above by refundTip. It never lowers it.
// - The side rule of the evidence (the order's own counterparties as evidence, NC26 / NC35). The
//   template authentication and the identity check hold it (EVHASH, EVP2SH, EVTPL hold; EVID
//   flips NC35).
// - Fill `require(tScale > 0)`. Both scales are positive, as in KobPair.
//   - For an ASK, tScale is the scale of B, which a fill does not read. B's scale enters only the
//     evidence, and every evidence order, KobPair included, refuses a non-positive scale, so the
//     comparison with it fails anyway.
//   - For a BID, it is the scale of A, the BID twin of NC114. It is a hostile field of the maker's
//     own order and has no scenario of its own.
// - The top-up `require(have >= 0)`, as in KobPair: `have` is read from the P2SH input tTplIn of
//   T's template, a UTXO the token program created, whose amount is non-negative.
//
// Delivery modes: every delivery-mode require is a DM-CP* entry, witnessed by
// pair_harness::mode_battery and kron_t_battery (shared with KobPair, pair DM-P*). DM-CP4 (the
// bought-custody's `tFamily == FAM_KCC20`) is defence in depth, as pair DM-P12. The BID exit's S
// profit pins under dS (DM-CP21 / DM-CP22) are witnessed by the sell-first re-arms NCR1b / NCR1c of
// kob_ifd_pair_tests::cond_rpt_profit. The evidence interval sign `iv >= 0` (AUDIT-2026-10, section 12)
// is EVIV (rd: NC5V, NC3V) and EVBIV (evLeg: NC2V).
import { del, rep, rx } from '../lib/edits.mjs';

export const suite = {
  name: 'cond-pair',
  family: 'pair orders: KobCondPair (excl. repeat merges)',
  testBin: 'kob_cond_pair_tests',
  srcDir: 'contracts/orders',
  templateMarker: null,
  expectedTemplates: 1,
};

const F = 'KobCondPair';
const SET = 'cond_pair_settlement';
const EV0 = 'cond_pair_evidence_ev0';
const EV1 = 'cond_pair_evidence_ev1';
const EXP = 'cond_pair_evidence_exposure';
const TR = 'cond_pair_trailing';
const UP = 'cond_pair_updates';
const LIF = 'cond_pair_lifecycle';
const OV = 'cond_pair_overflow';
const CUS = 'cond_pair_custody';
const FIL = 'cond_pair_fills';
const CAR = 'cond_pair_carriers';
const MISC = 'cond_pair_evidence_misc';
const DM = 'cond_pair_delivery_modes';
// The re-arm profit of a BID exit (dS), in the kob_ifd_pair_tests binary.
const RPT = 'kob_ifd_pair_tests::cond_rpt_profit';
// The evidence of another extension commitment (another kob-tests binary).
const AUDC = 'audit_pair_sec_tests::aud_ext_cond_pair_refuses_evidence_of_another_extension_commitment';

const both = id => [`${id}a`, `${id}b`];

// Anchors for function-scoped rx edits.
const A_EVLEG = '    function evLeg(int ev, bool ask, byte[32] tok, int fam, int sc, byte[32] ext, int tk, byte[32] tokTpl, int tokPre, int tokSuf,';
const A_RD = '    function rd(int ev, bool ask, bool pair, byte[32] tok, int fam, int sc, byte[32] ext, byte[32] kTpl, int kPre, int kSuf,';

// The custody tk of the ask / pair evidence is a holder UTXO of the token's program. These are
// tplState without the template-hash check (P2SH kept) and without the P2SH check (template hash
// kept), called for tk only (lib/touch.mjs NO_HASH / NO_P2SH).
const TPL_END = '        return rs.slice(pre, pre + stLen);\n    }\n';
const NO_HASH = `
    function tplStateNoHash(int idx, int pre, int stLen, int suf) : byte[] {
        int size = pre + stLen + suf;
        int base = OpTxInputScriptSigLen(idx) - size;
        byte[] rs = OpTxInputScriptSigSubstr(idx, base, base + size);
        require(tx.inputs[idx].scriptPubKey == byte[](new ScriptPubKeyP2SHFromRedeemScript(rs)));
        return rs.slice(pre, pre + stLen);
    }
`;
const NO_P2SH = `
    function tplStateNoP2sh(int idx, int pre, int stLen, int suf, byte[32] tpl) : byte[] {
        int size = pre + stLen + suf;
        int base = OpTxInputScriptSigLen(idx) - size;
        byte[] rs = OpTxInputScriptSigSubstr(idx, base, base + size);
        require(blake3(byte[](pre as byte[8]) + rs.slice(0, pre) + byte[](suf as byte[8]) + rs.slice(pre + stLen, size)) == tpl);
        return rs.slice(pre, pre + stLen);
    }
`;
const tkNoHash = a => [rep(TPL_END, TPL_END + NO_HASH), rx(a, /tplState\(tk, ([^,]+), ([^,]+), ([^,]+), [^)]+\)/, m => `tplStateNoHash(tk, ${m[1]}, ${m[2]}, ${m[3]})`)];
const tkNoP2sh = a => [rep(TPL_END, TPL_END + NO_P2SH), rx(a, /tplState\(tk, /, 'tplStateNoP2sh(tk, ')];
// The owner / covenant-marker comparison of the custody state read.
const OWNER = /require\(cs\.slice\(ow, ow \+ 32 \+ mark\.length\) == byte\[\]\(OpInputCovenantId\(ev\)\) \+ mark\);/;

const A_TRAIL = '            bool cap = true;\n            if (trail) {';
const A_UPDATE = '        if (update) {\n            // UPDATE: never next to the repeat entry';

export const mutations = [
  // ---- the order's own identity and custody
  { id: 'S1', file: F, test: SET, expect: both('NC17'), note: 'the order is the only input of its covenant id (a sibling UTXO of the id)', edits: [del('        require(OpCovInputCount(selfId) == 1);\n')] },
  { id: 'C1', file: F, test: SET, expect: ['NC04a', 'NC04b'], note: 'exact custody: held == custody', edits: [del('            require(held == custody);\n')] },
  { id: 'C2', file: F, test: LIF, expect: both('NC82'), inputOnly: both('NC82'), note: 'a refund needs a positive custody (a zero custody leaves output i unpinned)', edits: [del('                require(custody > 0);\n')] },
  // ---- strays of both tokens (fill and refund share the top-of-entry guards)
  { id: 'G1', file: F, run: { [SET]: ['NC06a', 'NC06b', 'NC08a', 'NC08b'], [UP]: ['NC76'] }, note: 'no S input owned by this id but the custody (fill, refund; the update spends none)', edits: [del('        noStrays(sCovId, selfId, cust, sOff);\n')] },
  { id: 'G2', file: F, run: { [SET]: ['NC07a', 'NC07b', 'NC09a', 'NC09b'], [UP]: ['NC77'] }, note: 'no T input owned by this id', edits: [del('        noStrays(tCovId, selfId, tc, tOff);\n')] },
  { id: 'G3', file: F, test: UP, expect: ['NC76'], note: 'an update spends no S input of the order (cust = -1 so the custody is not exempted)', edits: [rep('        if (update) { cust = 0 - 1; }', '        if (update) { cust = custIn; }')] },
  // The unrolled scan slot by slot, and its bound. One shared function serves both, so the T scan
  // of a TP fill witnesses each line. A 9th input of a KCC-20 token is beyond the scan. The token
  // program refuses it on its own input, so only the order flips.
  ...[0, 1, 2, 3, 4, 5, 6, 7].map(k => ({ id: `GS${k}`, file: F, test: SET, expect: [`NC18t${k}`], note: `noStrays scan slot ${k}: a stray of the order at the input of slot ${k} of its token`, edits: [rep(`require(byte[32](OpTxInputScriptSigSubstr(x${k}, e${k}, e${k} + 32)) != me);`, 'require(true);')] })),
  { id: 'GB', file: F, test: SET, expect: ['NC19t'], inputOnly: ['NC19t'], note: 'noStrays bound: at most MAX_TOK_IN = 8 inputs of the token (a 9th is not scanned; the KCC-20 program refuses it on its own input)', edits: [del('        require(cnt <= MAX_TOK_IN);\n')] },
  // ---- settlement (leg fill)
  { id: 'N1', file: F, test: SET, expect: ['NC05'], note: 'n <= amountLeft', edits: [del('                require(n <= amountLeft);\n')] },
  { id: 'N2', file: F, test: SET, expect: ['NC01'], note: 'an ask receives at least the ceil', edits: [del('                    require(tOut >= quoteOf(n, legPrice, sA, sA - 1));\n')] },
  { id: 'N2r', file: F, test: SET, expect: ['NC01'], note: "an ask's leg price is rounded up", edits: [rep('                    require(tOut >= quoteOf(n, legPrice, sA, sA - 1));', '                    require(tOut >= quoteOf(n, legPrice, sA, 0));')] },
  { id: 'N3', file: F, test: SET, expect: ['NC02'], note: 'a bid pays at most the floor', edits: [del('                    require(sOut <= quoteOf(n, legPrice, sA, 0));\n')] },
  { id: 'N4', file: F, test: SET, expect: ['NC03'], note: 'a bid receives exactly n', edits: [del('                    require(tOut == n);\n')] },
  // ---- the maker's token at output i and the S outputs
  { id: 'O1', file: F, run: { [SET]: both('NC11'), [LIF]: both('NC84') }, note: "the maker's token / the S output pinned (owner, amount, index)", edits: [del('                require(tx.outputs[outIdx].scriptPubKey == byte[](new ScriptPubKeyP2SHFromRedeemScript(\n                    trs.slice(0, sPre) + tokenState(sFamily, outAmount, outOwner, rest, gx) + trs.slice(sPre + sLen, trs.length)\n                )));\n')] },
  { id: 'O2', file: F, test: SET, expect: both('NC16'), note: 'the S output carries the S covenant', edits: [del('                require(OpOutputCovenantId(outIdx) == sCovId);\n')] },
  { id: 'O3', file: F, test: SET, expect: both('NC13'), note: "the maker's token output at i is pinned (delivery / profit; the pin is now split: this is the T pin, the BID exit's S profit pin under dS is a separate check)", edits: [del('                require(tx.outputs[dIdx].scriptPubKey == byte[](new ScriptPubKeyP2SHFromRedeemScript(\n                    tr.slice(0, tPre) + dSt + tr.slice(tPre + tLen, tr.length)\n                )));\n')] },
  { id: 'O4', file: F, test: SET, expect: both('NC14'), note: "the maker's token output carries its token covenant (split like O3: this is the T delivery's)", edits: [del('                require(OpOutputCovenantId(dIdx) == tCovId);\n')] },
  { id: 'K1', file: F, test: SET, expect: both('NC10'), note: 'one continuation on a partial fill', edits: [rx('        if (cont) {', /require\(OpCovOutputCount\(selfId\) == 1\);/, 'require(true);')] },
  // ---- evidence
  // rd reads the A leg (mode 0) and the pair order (mode 1). evLeg reads the B leg (mode 0).
  // tplState authenticates both. Scenarios that doctor the evidence order's own state also fail
  // that order's input (inputOnly), because the proof is the conditional's own input.
  // rd (A leg / pair order)
  { id: 'EVPUSH', file: F, run: { [EV0]: both('NC2C'), [EV1]: both('NC3C') }, note: 'rd: the evidence sigscript starts with the 8-byte fill push (a cancel ground to read as a fill)', edits: [rx(A_RD, /require\(OpTxInputScriptSigSubstr\(ev, 0, 1\) == byte\[\]\(0x08\)\);/, 'require(true);')] },
  { id: 'EVN', file: F, run: { [EV0]: both('NC20'), [EV1]: both('NC30') }, inputOnly: [...both('NC20'), ...both('NC30')], note: 'rd: the evidence is filled (n > 0)', edits: [rx(A_RD, /require\(n > 0\);/, 'require(true);')] },
  { id: 'EVMT', file: F, run: { [EV0]: both('NC24'), [EV1]: both('NC34') }, inputOnly: both('NC24'), note: 'rd: n >= minTouch', edits: [rx(A_RD, /require\(n >= minN\);/, 'require(true);')] },
  { id: 'EVID', file: F, run: { [EV0]: [...both('NC22'), ...both('NC23')], [EV1]: [...both('NC32'), ...both('NC33'), ...both('NC35')] }, inputOnly: [...both('NC22'), ...both('NC23'), ...both('NC32'), ...both('NC33'), ...both('NC35')], note: 'rd: token and scale (mode 1: side, S, T and both scales) are the order\'s', edits: [rx(A_RD, /require\(got == want\);/, 'require(true);')] },
  { id: 'EVSLOPE', file: F, run: { [EV0]: both('NC21'), [EV1]: both('NC31') }, inputOnly: [...both('NC21'), ...both('NC31')], note: 'rd: the evidence is not decaying', edits: [rx(A_RD, /require\(int\(byte\[8\]\(o\.slice\(208 \+ w, 216 \+ w\)\)\) == 0\);/, '')] },
  { id: 'EVREST', file: F, run: { [EXP]: ['NC50', 'NC52', 'NC53', 'NC51a'], [EV1]: both('NC3E') }, inputOnly: ['NC52', 'NC53'], note: 'rd: rested >= minRestDaa before the lock (every exposure term)', edits: [rx(A_RD, /require\(tx\.daa >= exposed \+ minRestDaa\);/, 'require(true);')] },
  { id: 'EVIV', file: F, run: { [EXP]: ['NC5V'], [EV1]: both('NC3V') }, inputOnly: ['NC5V', ...both('NC3V')], note: 'rd: the evidence interval is not negative (an A evidence / pair evidence one DAA old with interval -10^12 would arm the stop; audit 2026-10-29 F1)', edits: [rx(A_RD, /\n\s*require\(iv >= 0\);/, '')] },
  { id: 'EVINT', file: F, test: EXP, expect: ['NC53'], inputOnly: ['NC53'], note: 'rd: the interval exposure term', edits: [rx(A_RD, /int exposed = OpTxInputDaaScore\(ev\) \+ iv;/, 'int exposed = OpTxInputDaaScore(ev);')] },
  { id: 'EVACT', file: F, test: EXP, expect: ['NC52'], inputOnly: ['NC52'], note: 'rd: the activeFrom exposure term', edits: [rx(A_RD, /int act = int\(byte\[8\]\(o\.slice\(163 \+ d, 171 \+ d\)\)\);/, 'int act = 0;')] },
  { id: 'EVTKDAA', file: F, test: EXP, expect: ['NC51a'], note: "rd: the ask evidence's custody DAA exposure term", edits: [rx(A_RD, /int td = OpTxInputDaaScore\(tk\);/, 'int td = 0;')] },
  { id: 'EVTK', file: F, test: 'cond_pair_evidence_tk', expect: ['NC59a'], note: "rd: the ask evidence's custody is a token input of its token", edits: [rx(A_RD, /require\(OpInputCovenantId\(tk\) == cTok\);/, 'require(true);')] },
  { id: 'EVTKOWN', file: F, test: EXP, expect: ['NC57a'], note: "rd: the ask evidence's custody is owned by the evidence ask (covenant marker)", edits: [rx(A_RD, OWNER, 'require(true);')] },
  // The custody is a holder UTXO of the token's program. The attacks name tk at an OLD stand-in
  // that carries the token's covenant id and reads the evidence as owner.
  // - NC5H / NC3H: a look-alike holder of another program.
  // - NC5S / NC3S: the genuine holder redeem on a non-P2SH input.
  // Mode 0 is the A ask, mode 1 the pair order's custody. The real custody is used fresh. The
  // evidence order's own stray guard and the token program refuse the stand-in at their inputs:
  // inputOnly.
  { id: 'EVTKTPL', file: F, test: EXP, expect: ['NC5Ha', 'NC3Ha', 'NC3Hb'], inputOnly: ['NC5Ha', 'NC3Ha', 'NC3Hb'], note: "rd: the ask / pair evidence's custody is a holder of the token's program (template hash; P2SH kept): an old look-alike holder of another program refused", edits: tkNoHash(A_RD) },
  { id: 'EVTKP2SH', file: F, test: EXP, expect: ['NC5Sa', 'NC3Sa', 'NC3Sb'], inputOnly: ['NC5Sa', 'NC3Sa', 'NC3Sb'], note: "rd: the ask / pair evidence's custody is the P2SH of the holder redeem it shows (template hash kept): an old non-P2SH input with the genuine redeem refused", edits: tkNoP2sh(A_RD) },
  // The evidence trades the order's commitments. The attacks (audit_pair_sec_tests,
  // NAUD-EXT-C<mode><side>[B]) move every unit of A (or of B) to another commitment next to an arm
  // update. Without the check every input accepts them.
  { id: 'EVEXT', file: F, test: AUDC, expect: ['NAUD-EXT-C0b'], note: "rd: a KCC-20 KAS-book bid of A names A's commitment (its extensionCommitment, read with its scale)", edits: [rx(A_RD, /byte\[\] got = o\.slice\(34, 66\) \+ o\.slice\(118, 126 \+ d\);/, 'byte[] got = o.slice(34, 66) + o.slice(118, 126 + d);\n        if (!ask && fam != FAM_KRON) { got = o.slice(34, 66) + byte[](ext) + o.slice(150, 159); }')] },
  { id: 'EVCEXT', file: F, test: AUDC, expect: ['NAUD-EXT-C0a', 'NAUD-EXT-C1a', 'NAUD-EXT-C1bB'], note: "rd: a KCC-20 custody of the ask / pair evidence is of its token's commitment (mode 0 the A ask; mode 1 the pair order's S)", edits: [rx(A_RD, /if \(cFam != FAM_KRON\) \{ require\(byte\[32\]\(cs\.slice\(80, 112\)\) == cExt\); \}/, '')] },
  { id: 'EVTEXT', file: F, test: AUDC, expect: ['NAUD-EXT-C1aB', 'NAUD-EXT-C1b'], note: "rd: the pair evidence's tExt is the commitment of its T (B of a pair ASK, A of a pair BID)", edits: [rx(A_RD, /\+ byte\[\]\(tI\) \+ byte\[\]\(tE\)\n\s*\+ byte\[\]\(0x08\)/, '+ byte[](tI) + byte[](0x08)'), rx(A_RD, /o\.slice\(238, 279\)/, 'o.slice(270, 279)')] },
  // evLeg (the B leg of mode 0)
  { id: 'EVBPUSH', file: F, test: EXP, expect: both('NC5D'), note: 'evLeg: the B evidence sigscript starts with the 8-byte fill push (a cancel ground to read as a fill)', edits: [rx(A_EVLEG, /require\(OpTxInputScriptSigSubstr\(ev, 0, 1\) == byte\[\]\(0x08\)\);/, 'require(true);')] },
  { id: 'EVBN', file: F, test: EV0, expect: both('NC2N'), inputOnly: both('NC2N'), note: 'evLeg: the B evidence is filled (n > 0)', edits: [rx(A_EVLEG, /require\(n > 0\);/, 'require(true);')] },
  { id: 'EVBMT', file: F, test: EV0, expect: both('NC25'), inputOnly: both('NC25'), note: 'evLeg: n_B >= ceil(minTouch * stop / scale(A))', edits: [rx(A_EVLEG, /require\(n >= minN\);/, 'require(true);')] },
  { id: 'EVBTOK', file: F, test: EV0, expect: both('NC2T'), inputOnly: both('NC2T'), note: 'evLeg: the B evidence is of token B', edits: [rx(A_EVLEG, /require\(byte\[32\]\(o\.slice\(34, 66\)\) == tok\);/, 'require(true);')] },
  { id: 'EVBSCALE', file: F, test: EV0, expect: both('NC28'), inputOnly: both('NC28'), note: "evLeg: the B evidence quotes at B's scale", edits: [rx(A_EVLEG, /require\(int\(byte\[8\]\(q\.slice\(0, 8\)\)\) == sc\);/, '')] },
  { id: 'EVBSLOPE', file: F, test: EV0, expect: both('NC29'), inputOnly: both('NC29'), note: 'evLeg: the B evidence is not decaying', edits: [rx(A_EVLEG, /require\(int\(byte\[8\]\(r\.slice\(18, 26\)\)\) == 0\);/, '')] },
  { id: 'EVBREST', file: F, run: { [EV0]: [...both('NC2E'), ...both('NC2I'), ...both('NC2A')], [EXP]: ['NC51b'] }, inputOnly: [...both('NC2I'), ...both('NC2A')], note: 'evLeg: rested >= minRestDaa (every exposure term)', edits: [rx(A_EVLEG, /require\(tx\.daa >= exposed \+ minRestDaa\);/, 'require(true);')] },
  { id: 'EVBIV', file: F, test: EV0, expect: both('NC2V'), inputOnly: both('NC2V'), note: 'evLeg: the B evidence interval is not negative (a B evidence one DAA old with interval -10^12 would arm the stop; audit 2026-10-29 F1)', edits: [rx(A_EVLEG, /\n\s*require\(iv >= 0\);/, '')] },
  { id: 'EVBINT', file: F, test: EV0, expect: both('NC2I'), inputOnly: both('NC2I'), note: 'evLeg: the interval exposure term', edits: [rx(A_EVLEG, /int exposed = OpTxInputDaaScore\(ev\) \+ iv;/, 'int exposed = OpTxInputDaaScore(ev);')] },
  { id: 'EVBACT', file: F, test: EV0, expect: both('NC2A'), inputOnly: both('NC2A'), note: 'evLeg: the activeFrom exposure term', edits: [rx(A_EVLEG, /int act = int\(byte\[8\]\(q\.slice\(45, 53\)\)\);/, 'int act = 0;')] },
  { id: 'EVBTKDAA', file: F, test: EXP, expect: ['NC51b'], note: "evLeg: the ask evidence's custody DAA exposure term", edits: [rx(A_EVLEG, /int td = OpTxInputDaaScore\(tk\);/, 'int td = 0;')] },
  { id: 'EVBTK', file: F, test: 'cond_pair_evidence_tk', expect: ['NC59b'], note: "evLeg: the ask evidence's custody is a token input of its token", edits: [rx(A_EVLEG, /require\(OpInputCovenantId\(tk\) == tok\);/, 'require(true);')] },
  { id: 'EVBTKOWN', file: F, test: EXP, expect: ['NC57b'], note: "evLeg: the ask evidence's custody is owned by the evidence ask", edits: [rx(A_EVLEG, OWNER, 'require(true);')] },
  { id: 'EVBTKTPL', file: F, test: EXP, expect: ['NC5Hb'], inputOnly: ['NC5Hb'], note: "evLeg: the B ask evidence's custody is a holder of token B's program (template hash; P2SH kept): an old look-alike holder of another program refused", edits: tkNoHash(A_EVLEG) },
  { id: 'EVBTKP2SH', file: F, test: EXP, expect: ['NC5Sb'], inputOnly: ['NC5Sb'], note: "evLeg: the B ask evidence's custody is the P2SH of the holder redeem it shows (template hash kept): an old non-P2SH input with the genuine redeem refused", edits: tkNoP2sh(A_EVLEG) },
  { id: 'EVBEXT', file: F, test: AUDC, expect: ['NAUD-EXT-C0aB'], note: "evLeg (AUD-EXT): a KCC-20 bid of B names B's commitment", edits: [rx(A_EVLEG, /require\(byte\[32\]\(o\.slice\(118, 150\)\) == ext\);/, 'require(true);')] },
  { id: 'EVBTKEXT', file: F, test: AUDC, expect: ['NAUD-EXT-C0bB'], note: "evLeg (AUD-EXT): the custody of a KCC-20 ask of B is of B's commitment", edits: [rx(A_EVLEG, /if \(fam != FAM_KRON\) \{ require\(byte\[32\]\(cs\.slice\(80, 112\)\) == ext\); \}/, '')] },
  // tplState (both readers)
  { id: 'EVHASH', file: F, run: { [EXP]: ['NC58'] }, hold: { [EV0]: both('NC26'), [EXP]: ['NC54', 'NC55', 'NC56'] }, note: 'the evidence template hash (a look-alike P2SH redeem; the wrong side and a wrong input are also refused by the P2SH check or the fill push)', edits: [rx('    function tplState(int idx, int pre, int stLen, int suf, byte[32] tpl) : byte[] {', /require\(blake3\([\s\S]*?\) == tpl\);/, 'require(true);')] },
  { id: 'EVP2SH', file: F, run: { [EXP]: ['NC5P'] }, hold: { [EV0]: both('NC26'), [EXP]: ['NC54', 'NC55', 'NC56'] }, note: 'the evidence is a P2SH spend of the redeem it shows (a planted UTXO with genuine redeem bytes)', edits: [rx('    function tplState(int idx, int pre, int stLen, int suf, byte[32] tpl) : byte[] {', /require\(tx\.inputs\[idx\]\.scriptPubKey == byte\[\]\(new ScriptPubKeyP2SHFromRedeemScript\(rs\)\)\);/, 'require(true);')] },
  // The implied-rate comparison (arm and trailing validity).
  { id: 'EVARM', file: F, run: { [EV1]: both('NC36'), [TR]: both('NC60') }, inputOnly: both('NC36'), note: 'the implied rate reaches the stop / the trail is valid (a >= q hi, a <= q lo)', edits: [rx('            int q = quoteOf(x, b, sB, c);', /if \(hi\) \{\n\s*require\(a >= q\);\n\s*\} else \{\n\s*require\(a <= q\);\n\s*\}/, 'require(true);')] },
  // ---- trailing
  { id: 'TRMAX', file: F, test: TR, expect: both('NC61'), note: 'the trail is maximal (a < q2 hi, a > q2 lo)', edits: [rx('            if (!cap) {', /if \(hi\) \{\n\s*require\(a < q2\);\n\s*\} else \{\n\s*require\(a > q2\);\n\s*\}/, 'require(true);')] },
  // The same comparisons one branch at a time. The branches are hi and lo. In hi the A leg is a
  // bid: arm a buy stop, trail a sell stop.
  { id: 'EVARMH', file: F, run: { [EV1]: ['NC36b'], [TR]: ['NC60a'] }, inputOnly: ['NC36b'], note: 'hi branch: a buy stop arms only at a rate >= its stop; a sell stop trails only to a valid stop', edits: [rep('require(a >= q);', 'require(true);')] },
  { id: 'EVARML', file: F, run: { [EV1]: ['NC36a'], [TR]: ['NC60b'] }, inputOnly: ['NC36a'], note: 'lo branch: a sell stop arms only at a rate <= its stop; a buy stop trails only to a valid stop', edits: [rep('require(a <= q);', 'require(true);')] },
  { id: 'TRMAXH', file: F, test: TR, expect: ['NC61a'], note: 'hi branch: a sell stop trails maximally', edits: [rep('require(a < q2);', 'require(true);')] },
  { id: 'TRMAXL', file: F, test: TR, expect: ['NC61b'], note: 'lo branch: a buy stop trails maximally', edits: [rep('require(a > q2);', 'require(true);')] },
  { id: 'TRK', file: F, hold: { [TR]: both('NC60') }, note: 'k > 0 in the trail branch (k <= 0 is an arm; the validity / maximality checks also bind)', edits: [rx(A_TRAIL, /require\(k > 0\);/, 'require(true);')] },
  { id: 'TRWAIT', file: F, test: TR, expect: both('NC63'), note: 'at most one ratchet per trailWait', edits: [rx(A_TRAIL, /require\(this\.ageDaa >= trailWait\);/, 'require(true);')] },
  { id: 'TRCAPA', file: F, test: TR, expect: ['NC64a'], note: 'ASK trail stays below tpPrice', edits: [rx(A_TRAIL, /require\(newStop < tpPrice\);/, 'require(true);')] },
  { id: 'TRCAPB', file: F, test: TR, expect: ['NC64b'], note: 'BID trail stays above the floor (max(tpPrice, 0))', edits: [rx(A_TRAIL, /require\(newStop > floorP\);/, 'require(true);')] },
  // ---- update encodings and keeperTip
  { id: 'U1', file: F, test: UP, expect: ['NC70'], note: 'an update has n == 0', edits: [rx('        if (update) {\n            require(upd == 1);', /require\(n == 0\);/, 'require(true);')] },
  { id: 'U2', file: F, test: UP, expect: ['NC71'], note: 'upd is 0 or 1', edits: [rx('        bool update = upd != 0;', /require\(upd == 1\);/, 'require(true);')] },
  { id: 'U3', file: F, test: UP, expect: ['NC72'], note: 'only an unarmed stop is updated', edits: [rx(A_UPDATE, /require\(armed == 0\);/, 'require(true);')] },
  { id: 'U4', file: F, test: UP, expect: ['NC73'], note: 'the order has a stop leg', edits: [rx(A_UPDATE, /require\(stopPrice > 0\);/, 'require(true);')] },
  { id: 'U5', file: F, test: UP, expect: ['NC78'], note: 'an update waits for activeFrom', edits: [rx(A_UPDATE, /require\(tx\.daa >= activeFrom\);/, 'require(true);')] },
  { id: 'U6', file: F, test: UP, expect: ['NC74'], note: 'the keeper takes at most keeperTip (the continuation keeps value - keeperTip)', edits: [rep('            floor = tx.inputs[self].value - keeperTip;', '            floor = tx.inputs[self].value - keeperTip - 1;')] },
  { id: 'U7', file: F, test: UP, expect: ['NC75'], note: 'keeperTip >= 0 (hostile field)', edits: [rx(A_UPDATE, /require\(keeperTip >= 0\);/, 'require(true);')] },
  // ---- leg selection and stop band
  { id: 'L1', file: F, test: SET, expect: ['NC15'], inputOnly: ['NC15'], hold: { [FIL]: ['NC127'] }, note: 'a positive leg price (a sell stop with slipBps 10000 trades at 0; a KRON T also refuses the empty delivery; a zero stopPrice is held by `stopPrice > 0` too)', edits: [del('                require(legPrice > 0);\n')] },
  // ---- refund / cancel
  { id: 'E1', file: F, run: { [LIF]: [...both('NC80'), ...both('NC81')] }, note: 'refund only once due (expiry, 90 days idle)', edits: [rx('                // REFUND', /require\(tx\.daa >= idleEnd\);/, 'require(true);')] },
  { id: 'E2', file: F, test: LIF, expect: both('NC83'), note: 'a refund pays the maker everything but refundTip', edits: [del('                require(tx.outputs[self].value + refundTip >= carriers);\n')] },
  { id: 'E3', file: F, test: LIF, expect: both('NC85'), note: 'a refund (or a terminating fill) leaves no output bound to the order id', edits: [rx('        if (cont) {', /require\(OpCovOutputCount\(selfId\) == 0\);/, 'require(true);')] },
  { id: 'X1', file: F, test: LIF, expect: both('NC86'), note: 'cancel: SIGHASH_ALL only', edits: [del('        require(sb[64] == SIGHASH_ALL);\n')] },
  { id: 'X2', file: F, test: LIF, expect: both('NC87'), note: 'cancel: the maker signs', edits: [rep('        require(checkSig(s, maker));', '        require(sb.length == 65);')] },
  // ---- the custody: identity and codec (per family of S), planted custodies (generic)
  { id: 'C3r', file: F, test: CUS, expect: ['NC100sr'], inputOnly: ['NC100sr'], note: 'KRON custody owned by this order (the KRON program also refuses an owner not spent)', edits: [del('                require(byte[32](tin.slice(1, 33)) == selfId);\n')] },
  { id: 'C3k', file: F, test: CUS, expect: ['NC100sk'], inputOnly: ['NC100sk'], note: 'KCC-20 custody owned by this order (the KCC-20 program also refuses an owner not spent)', edits: [del('                require(byte[32](tin.slice(10, 42)) == selfId);\n')] },
  { id: 'C4r', file: F, test: CUS, expect: ['NC101sr'], inputOnly: ['NC101sr'], note: 'KRON custody of owner type 2 (covenant id)', edits: [del('                require(tin.slice(33, 36) == byte[](0x010208));\n')] },
  { id: 'C5r', file: F, test: CUS, expect: ['NC102sr'], note: 'KRON custody not a minter', edits: [del('                require(tin.slice(44, 46) == byte[](0x0100));\n')] },
  { id: 'C4k', file: F, test: CUS, expect: ['NC101sk'], note: 'KCC-20 custody of owner scheme 0x04, borrowing disabled', edits: [del('                require(tin.slice(43, 79) == byte[](0x04010020) + byte[](0 as byte[8]) + byte[](0 as byte[8]) + byte[](0 as byte[8]) + byte[](0 as byte[8])); // row 2: scheme 4, borrowing off, zero guard\n')] },
  { id: 'C10k', file: F, test: CUS, expect: ['NC107sk'], note: "KCC-20 custody of the extension commitment sExt (another commitment is another token; audit 2026-10-13: before, only kob_pair_custody_ext_tests asserted it)", edits: [del('                require(byte[32](tin.slice(80, 112)) == sExt);\n')] },
  { id: 'C6k', file: F, test: CUS, expect: ['NC102sk'], note: 'sFamily is 1 or 2 (hostile field read as KCC-20)', edits: [del('                require(sFamily == FAM_KCC20);\n')] },
  { id: 'C6tk', file: F, test: CUS, expect: ['NC103tk'], note: 'tFamily is 1 or 2 (hostile field read as KCC-20)', edits: [rep('            tOff = 1 - 46 - tSuf;\n        } else {\n            require(tFamily == FAM_KCC20);\n', '            tOff = 1 - 46 - tSuf;\n        } else {\n')] },
  { id: 'C0', file: F, test: CUS, expect: both('NC104'), note: 'the custody carries the S covenant (not a UTXO of another token owned by the order)', edits: [del('            require(OpInputCovenantId(custIn) == sCovId);\n')] },
  { id: 'CP2SH', file: F, test: CUS, expect: both('NC105'), note: 'the custody is a P2SH spend of its redeem (a planted UTXO of the S covenant id)', edits: [rx('    function tplRs(int idx, int pre, int stLen, int suf, byte[32] tpl) : byte[] {', /require\(tx\.inputs\[idx\]\.scriptPubKey == byte\[\]\(new ScriptPubKeyP2SHFromRedeemScript\(rs\)\)\);/, 'require(true);')] },
  { id: 'CHASH', file: F, test: CUS, expect: both('NC106'), note: "the custody's template is S's (a planted look-alike P2SH)", edits: [rx('    function tplRs(int idx, int pre, int stLen, int suf, byte[32] tpl) : byte[] {', /require\(blake3\([\s\S]*?\) == tpl\);/, 'require(true);')] },
  // ---- fill parameters, legs, stop band and auction
  { id: 'F1', file: F, test: FIL, expect: ['NC110'], note: 'no fill before activeFrom', edits: [rx('                // FILL', /require\(tx\.daa >= activeFrom\);/, 'require(true);')] },
  { id: 'F2', file: F, hold: { [FIL]: ['NC128'] }, note: 'fill n > 0: defence in depth (n = -1 under a hostile minFill: an ask then needs sOut == -1, a bid tOut == -1, negative token amounts)', edits: [del('                require(n > 0);\n')] },
  { id: 'F3', file: F, test: FIL, expect: ['NC111'], note: 'minimum fill', edits: [del('                require(n >= minFill || n == amountLeft);\n')] },
  { id: 'F4', file: F, test: FIL, expect: ['NC112'], note: 'tip >= 0 (hostile field)', edits: [del('                require(tip >= 0);\n')] },
  { id: 'F5', file: F, test: FIL, expect: ['NC113'], note: 'deliveryCarrier >= 0 (hostile field)', edits: [del('                require(deliveryCarrier >= 0);\n')] },
  { id: 'F6', file: F, test: FIL, expect: ['NC114'], note: 'scale(A) > 0 of an ask (sScale; a negative scale makes the ceil of the quote negative)', edits: [del('                require(sScale > 0);\n')] },
  { id: 'F7', file: F, hold: { [FIL]: ['NC115'] }, note: 'a TP fill needs tpPrice > 0 (defence in depth: a zero TP is also a zero legPrice)', edits: [del('                    require(tpPrice > 0);\n')] },
  { id: 'F7L', file: F, test: FIL, expect: ['NC115'], note: 'tpPrice > 0 and legPrice > 0 both removed: a TP fill of an order without a TP leg', edits: [del('                    require(tpPrice > 0);\n'), del('                require(legPrice > 0);\n')] },
  { id: 'F8', file: F, test: FIL, expect: ['NC116'], note: 'leg is 0 or 1 (leg 2 would fill an unarmed stop without evidence)', edits: [del('                    require(leg == 1);\n')] },
  { id: 'F9', file: F, hold: { [FIL]: ['NC127'] }, note: 'the stop leg needs stopPrice > 0: defence in depth (a zero stop is a zero legPrice)', edits: [del('                    require(stopPrice > 0);\n')] },
  { id: 'F9L', file: F, test: FIL, expect: ['NC127'], note: 'stopPrice > 0 and legPrice > 0 both removed: an armed stop of hostile stopPrice 0 sells for one unit of B', edits: [del('                    require(stopPrice > 0);\n'), del('                require(legPrice > 0);\n')] },
  { id: 'F10', file: F, test: FIL, expect: ['NC118'], note: 'slipBps >= 0 (hostile field)', edits: [del('                    require(slipBps >= 0);\n')] },
  { id: 'F11', file: F, test: FIL, expect: ['NC119'], note: 'slipBps <= 10000', edits: [del('                    require(slipBps <= 10000);\n')] },
  { id: 'F12', file: F, test: FIL, expect: ['NC120'], note: 'the auction time t is proven by CLTV', edits: [del('                            require(tx.daa >= t);\n')] },
  { id: 'F13', file: F, test: FIL, expect: ['NC121'], note: 'the auction time t is not before the origin', edits: [del('                            require(t >= newArmed);\n')] },
  { id: 'F14', file: F, test: FIL, expect: ['NC122'], note: 'the auction band opens linearly over bandDaa', edits: [del('                            if (e < bandDaa) { bps = slipBps * e / bandDaa; }\n')] },
  { id: 'F15', file: F, test: FIL, expect: ['NC123'], note: 'the fill that arms a stop with bandDaa > 0 trades at the stop itself', edits: [del('                        if (bandDaa > 0) {\n                            bps = 0;\n                        }\n')] },
  { id: 'F16', file: F, hold: { [OV]: ['NC92'] }, note: 'stopPrice <= MAX_STOP (defence in depth: a larger stop overflows the quote product anyway)', edits: [del('                    require(stopPrice <= MAX_STOP);\n')] },
  { id: 'F17', file: F, test: FIL, expect: ['NC124'], note: 'an ask releases exactly n', edits: [del('                    require(sOut == n);\n')] },
  { id: 'F18', file: F, test: FIL, expect: ['NC125'], note: 'a bid pays a non-negative amount', edits: [del('                    require(sOut >= 0);\n')] },
  { id: 'F19', file: F, test: FIL, expect: ['NC126'], note: 'the escrow pays the quote (an unfunded bid cannot be filled)', edits: [del('                require(outAmount >= 0);\n')] },
  { id: 'F20', file: F, test: FIL, expect: ['NC117'], note: 'side is 1 or 2 (a fill of hostile side 3)', edits: [rx('                int sA = tScale;', /require\(side == SIDE_BID\);/, 'require(true);')] },
  { id: 'F21', file: F, hold: { [MISC]: ['NC142'] }, note: 'side is 1 or 2 in the arming block: defence in depth (pairEv reads a side-3 order as an ASK, so its evidence token check refuses the BID evidence)', edits: [rx('            int sB = tScale;', /require\(side == SIDE_BID\);/, 'require(true);')] },
  // ---- the T template source, rests, returns, carriers
  { id: 'T1', file: F, test: CAR, expect: both('NC130'), inputOnly: both('NC130'), hold: { [CAR]: both('NC131') }, note: "the T template source's hash (a planted look-alike; the T program also refuses the bound look-alike output)", edits: [del('                require(blake3(byte[](tPre as byte[8]) + tr.slice(0, tPre) + byte[](tSuf as byte[8]) + tr.slice(tPre + tLen, tSize)) == tTplHash);\n')] },
  { id: 'T2', file: F, hold: { [CAR]: both('NC131') }, note: 'the T template source carries the T covenant: defence in depth (any T-covenant input is a genuine T program input whose bytes the hash pins; another program fails the hash)', edits: [del('                require(OpInputCovenantId(tTplIn) == tCovId);\n')] },
  { id: 'K2', file: F, test: CAR, expect: both('NC132'), note: 'the continuation is this script with the new mutable window', edits: [del('            require(tx.outputs[selfOut].scriptPubKey == contSpk(newStop, newArmed, cLeft, cCust, cBought));\n')] },
  { id: 'K3', file: F, test: CAR, expect: both('NC133'), note: 'the continuation keeps its floor (order value - deliveryCarrier - tip)', edits: [del('            require(tx.outputs[selfOut].value >= floor);\n')] },
  { id: 'K4', file: F, test: CAR, expect: both('NC134'), note: 'the custody rest keeps its carrier', edits: [rx('                    floor = tx.inputs[self].value - released - tipKas;', /require\(tx\.outputs\[custIn\]\.value >= tx\.inputs\[custIn\]\.value\);/, 'require(true);')] },
  { id: 'K5', file: F, test: CAR, expect: both('NC135'), note: 'the delivery carries deliveryCarrier', edits: [rx('                    floor = tx.inputs[self].value - released - tipKas;', /require\(tx\.outputs\[self\]\.value >= haveKas \+ onD\);/, 'require(true);')] },
  { id: 'K6', file: F, test: CAR, expect: ['NC136a'], note: 'a return keeps its carrier', edits: [rx('                            // what is left of the custody returns', /require\(tx\.outputs\[custIn\]\.value >= tx\.inputs\[custIn\]\.value\);/, 'require(true);')] },
  { id: 'K7', file: F, test: CAR, expect: ['NC136b'], note: 'done with a return: the maker gets the order value but the tip (now one `>= keep` check after the outAmount branch, shared with K8; removed here only for outAmount > 0)', edits: [rep('                        require(tx.outputs[self].value >= keep);\n', '                        if (outAmount == 0) { require(tx.outputs[self].value >= keep); }\n')] },
  { id: 'K8', file: F, test: CAR, expect: both('NC137'), note: 'sold out: every carrier back to the maker but the tip (now one `>= keep` check after the outAmount branch, shared with K7; removed here only for outAmount == 0)', edits: [rep('                        require(tx.outputs[self].value >= keep);\n', '                        if (outAmount > 0) { require(tx.outputs[self].value >= keep); }\n')] },
  { id: 'Q7', file: F, test: CAR, expect: ['NC138'], note: 'a rest keeps something in the custody (no continuation with an empty escrow)', edits: [del('                    require(outAmount > 0);\n')] },
  // ---- evidence mode argument, the B quote, trailing gap and step
  { id: 'EVMODE', file: F, test: MISC, expect: ['NC140'], note: 'evMode is 0 or 1', edits: [del('            require(evMode == 1);\n')] },
  { id: 'EVB0', file: F, test: MISC, expect: ['NC141'], inputOnly: ['NC141'], note: 'the B quote is positive (a buy stop would arm on any B ask at 0)', edits: [del('        require(b > 0);\n')] },
  { id: 'TRGAP', file: F, test: MISC, expect: ['NC143'], note: 'trailGap >= 0 (hostile field: a sell stop would trail above the rate)', edits: [rx(A_TRAIL, /require\(trailGap >= 0\);/, 'require(true);')] },
  { id: 'TRSTEP', file: F, hold: { [MISC]: ['NC144'] }, note: 'trailStep > 0: defence in depth (a zero / negative step makes validity and maximality contradict)', edits: [rx(A_TRAIL, /require\(trailStep > 0\);/, 'require(true);')] },
  { id: 'TRX', file: F, hold: { [MISC]: ['NC145'] }, note: "a buy stop's s' - gap >= 0: defence in depth (a negative x makes the validity a <= floor(x * b / sB) fail)", edits: [rx(A_TRAIL, /require\(x >= 0\);/, 'require(true);')] },
  // The delivery-mode lines no entry mutated before. The mode battery is
  // pair_harness::mode_battery, shared with KobPair (pair DM-P12 .. DM-P25).
  { id: "DM-CP4", file: F, hold: { [DM]: ["atrNM93","btrNM93"] }, note: "a bought-custody is KCC-20 only: defence in depth (a KRON T held as a custody is also refused by the custody's KCC-20 state equality, a KRON state starting with its owner push, not 0x08, and in a fill by mode == 0)", edits: [rep("            if (bought > 0) {\n                require(tFamily == FAM_KCC20);\n", "            if (bought > 0) {\n")] },
  { id: "DM-CP5", file: F, test: DM, expect: ["atkNM08","btkNM08"], inputOnly: ["atkNM08","btkNM08"], note: "mode 1 later fill: the bought-custody is the P2SH of the script its state is read from (a planted non-P2SH input of T's covenant id with the genuine custody redeem; on the public-mint and KaspaRocket programs the token program also refuses it)", edits: [rep("                require(tx.inputs[tTplIn].scriptPubKey == byte[](new ScriptPubKeyP2SHFromRedeemScript(tr)));\n                require(tr.slice(tPre, tPre + 112)", "                require(tr.slice(tPre, tPre + 112)")] },
  { id: "DM-CP6", file: F, test: DM, expect: ["atkNM01","btkNM01","atkNM02","btkNM02","atkNM03","btkNM03","atkNM04","btkNM04","atkNM07","btkNM07","atkNM05","btkNM05","atkNM06","btkNM06","atkNM19","btkNM19"], inputOnly: ["atkNM05","btkNM05","atkNM06","btkNM06"], note: "the bought-custody is known by its exact state (amount bought, plain owner = the order id, zero guard, the commitment)", edits: [del("                require(tr.slice(tPre, tPre + 112) == byte[](0x08) + byte[](bought as byte[8]) + cMid + tail);\n")] },
  { id: "DM-CP7", file: F, test: DM, expect: ["atkNM42","btkNM42"], note: "refund: the released bought-custody keeps its KAS", edits: [del("                    require(tx.outputs[tTplIn].value >= haveKas);\n")] },
  { id: "DM-CP8", file: F, test: DM, expect: ["atkNM51","btkNM51"], note: "mode >= 0 (hostile field: mode -1 would fill as mode 0)", edits: [del("                require(mode >= 0);\n")] },
  { id: "DM-CP9", file: F, test: DM, expect: ["atkNM50","btkNM50"], note: "mode <= 2 (hostile field: mode 3 would fill as mode 0)", edits: [del("                require(mode <= 2);\n")] },
  { id: "DM-CP10", file: F, test: DM, expect: ["atrNM91","btrNM91","atrNM92","btrNM92"], note: "a KRON T is delivered new: mode 0 only (NM90, mode 1, is not listed: its continuation keeps bought 0, which the continuation pin also refuses)", edits: [rep("                    // A KRON T is delivered new.\n                    require(mode == 0);\n", "                    // A KRON T is delivered new.\n")] },
  { id: "DM-CP11", file: F, test: DM, expect: ["atkNM67","btkNM67"], note: "mode 1: bought >= 0 (hostile field: bought -5 delivers a custody of n - 5, the matcher keeps 5)", edits: [del("                    require(bought >= 0);\n")] },
  { id: "DM-CP12", file: F, test: DM, expect: ["atkNM52b","btkNM52b","atkNM53b","btkNM53b"], hold: { [DM]: ["atkNM52","btkNM52","atkNM53","btkNM53"] }, note: "modes 0 and 2: bought == 0 (a mode-0 / mode-2 order with bought > 0 and its custody spent delivers n and leaves the custody's units to the matcher, NM52b / NM53b; without the custody, NM52 / NM53, the bought-custody check refuses it too)", edits: [del("                    require(bought == 0);\n")] },
  { id: "DM-CP13", file: F, test: DM, expect: ["atkNM62","btkNM62","atkNM77","btkNM77"], note: "mode 2 forms 1 and 2: recvThreshold > 0", edits: [del("                        require(recvThreshold > 0);\n")] },
  { id: "DM-CP14", file: F, test: DM, expect: ["atkNM65","btkNM65"], note: "mode 2 forms 1 and 2: topupTip >= 0 (hostile field)", edits: [del("                        require(topupTip >= 0);\n")] },
  { id: "DM-CP15", file: F, test: DM, expect: ["atkNM64","btkNM64","atkNM86","btkNM86","atkNM87","btkNM87"], note: "mode 2: topupTip <= deliveryCarrier", edits: [del("                        require(topupTip <= deliveryCarrier);\n")] },
  { id: "DM-CP16", file: F, test: DM, expect: ["atkNM63b","btkNM63b"], hold: { [DM]: ["atkNM63","btkNM63"] }, note: "mode 2: form is 0, 1 or 2 (form 3 would fill as a top-up, NM63b; form 3 on a form-1 build, NM63, is also refused by the top-up's receive-state checks)", edits: [del("                            require(form == 2);\n")] },
  { id: "DM-CP17", file: F, test: DM, expect: ["atkNM79","btkNM79"], inputOnly: ["atkNM79","btkNM79"], note: "mode 2 top-up: the receive UTXO is the P2SH of the script its state is read from", edits: [rep("                            require(OpAuthOutputIdx(tTplIn, 0) == self);\n                            require(tx.inputs[tTplIn].scriptPubKey == byte[](new ScriptPubKeyP2SHFromRedeemScript(tr)));\n", "                            require(OpAuthOutputIdx(tTplIn, 0) == self);\n")] },
  { id: "DM-CP18", file: F, test: DM, expect: ["atkNM70","btkNM70"], note: "top-up: the receive UTXO is the maker's", edits: [del("                            require(rst.slice(9, 47) == rcv);\n")] },
  { id: "DM-CP19", file: F, test: DM, expect: ["atkNM71","btkNM71"], note: "top-up: the receive UTXO's threshold is at least recvThreshold", edits: [del("                            require(int(byte[8](rst.slice(47, 55))) >= recvThreshold);\n")] },
  { id: "DM-CP20", file: F, test: DM, expect: ["atkNM72","btkNM72"], hold: { [DM]: ["atkNM73","btkNM73"] }, note: "top-up: the receive UTXO's guard is canonical (NM72) and it carries tExt: defence in depth for the commitment, since output i is pinned with tExt and the token program keeps the successor's commitment (NM73 held)", edits: [del("                            require(rst.slice(55, 112) == zg.slice(8, 32) + tail);\n")] },
  // The BID exit's re-arm pays its profit in S (dS) at output i (kob_ifd_pair_tests::cond_rpt_profit).
  { id: "DM-CP21", file: F, run: { [RPT]: ["NCR1b"] }, note: "a re-arming BID exit pays the maker exactly its S profit dOut at output i (the S twin of cond-pair-rpt CR1)", edits: [rx("                if (dS) {", /\n\s*require\(tx\.outputs\[self\]\.scriptPubKey == [\s\S]*?\)\)\);/, '')] },
  { id: "DM-CP22", file: F, run: { [RPT]: ["NCR1c"] }, note: "a re-arming BID exit's S profit is bound to S's covenant (an unbound copy of the profit script holds nothing; the profit goes to the matcher)", edits: [rx("                if (dS) {", /\n\s*require\(OpOutputCovenantId\(self\) == sCovId\);/, '')] },
];
mutations.push(
  // Both template checks of the evidence removed. The evidence is the order's own counterparties
  // (wrong side), the order, a token input or a P2PK input.
  { id: 'EVTPL', file: F, hold: { [EV0]: both('NC26'), [EXP]: ['NC54', 'NC55', 'NC56'] }, note: 'evidence template hash and P2SH both removed: the wrong side (the order own counterparties) and the order / a token / a P2PK input are still refused (state read at the other template offsets fails the token / scale identity; the fill push refuses token / P2PK inputs)', edits: [rx('    function tplState(int idx, int pre, int stLen, int suf, byte[32] tpl) : byte[] {', /require\(tx\.inputs\[idx\]\.scriptPubKey == byte\[\]\(new ScriptPubKeyP2SHFromRedeemScript\(rs\)\)\);\n\s*require\(blake3\([\s\S]*?\) == tpl\);/, 'require(true);')] },
);

// Delivery modes (docs/design/bid-delivery-spec.md). A booked exit's re-arming fill delivers in
// mode 0.
mutations.push(
  { id: "DM-CP1", file: F, test: DM, expect: ["yNM82"], inputOnly: ["yNM82"], note: "a re-arming fill (the entry present) is mode 0", edits: [rep("                        rearm = true;\n                        require(mode == 0);\n", "                        rearm = true;\n")] },
  { id: "DM-CP2", file: F, test: "cond_pair_second_topup", expect: ["aNM20","bNM20"], note: "mode 2 top-up: output i is the receive UTXO's successor (DLV-07: a second order claims the receive UTXO another order tops up)", edits: [del("                            require(OpAuthOutputIdx(tTplIn, 0) == self);\n")] },
  { id: "DM-CP3", file: F, test: DM, expect: ["atkNM85","btkNM85"], note: "mode 2 top-up: output i is the receive UTXO's successor (DLV-07, one order: the successor at a lower output, output i a copy of its state)", edits: [del("                            require(OpAuthOutputIdx(tTplIn, 0) == self);\n")] },
);
