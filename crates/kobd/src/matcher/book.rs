//! What the matcher and the keepers read: the [`OrderBookView`] trait, which the indexer
//! implements, and [`MemoryBook`] for tests, dry runs and snapshot files.
//!
//! A view lists only **validated** orders (`docs/spec/matcher.md` §1.1): a valid placement record,
//! a fresh covenant id, and for ask-side kinds exactly one custody UTXO holding `amountLeft` base
//! units (§1.2). Stray token UTXOs owned by an order id are reported with the order, so that
//! nothing mistakes them for liquidity. Matchers and keepers never spend them.

use std::collections::{BTreeMap, BTreeSet};

use kob_protocol::state::{AnyState, TokenState};
use kob_protocol::tx::{OrderUtxo, TokenUtxo, Utxo};
use serde::{Deserialize, Serialize};

use super::family::Family;

/// A 32-byte covenant id (order identity).
pub type CovId = [u8; 32];

/// An outpoint `(transaction id, index)`.
pub type Outpoint = ([u8; 32], u32);

/// Outpoint of a UTXO.
pub fn outpoint(u: &Utxo) -> Outpoint {
    (u.transaction_id, u.index)
}

/// One listed order: its current UTXO and state, its custody (ask-side kinds) and what the
/// placement record said beyond the state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListedOrder {
    /// Token family of the order, informational: the kind of the state (`KobAsk` / `KobAskKron`)
    /// names it.
    #[serde(default = "super::family::default_family")]
    pub family: Family,
    /// The order UTXO (covenant id set) and its decoded state.
    pub order: OrderUtxo<AnyState>,
    /// Token-holding kinds: the custody, which is the first of `AnyState::custodies`, owned by the
    /// order id. For an ask it holds exactly `amountLeft` base units, for a pair order the token it
    /// holds, and for a pair entry the A custody or the B escrow.
    #[serde(default)]
    pub custody: Option<TokenUtxo>,
    /// The second custody of an order that holds two (a sell-first `KobIfdPair`: its B prefund next
    /// to its A custody).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custody_b: Option<TokenUtxo>,
    /// A mode-1 order's bought-custody (`bought > 0`): one live token UTXO owned by the order id, as the
    /// indexer proved it. Refunds and fills of the order spend it. It is never a stray.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bought_custody: Option<TokenUtxo>,
    /// Day orders: wall-clock deadline (UTC unix seconds) from the placement record (§10.10).
    #[serde(default, with = "kob_protocol::json::field")]
    pub deadline: Option<u64>,
    /// DAA score at which the view first listed this order UTXO (class-1 freshness, §3.1).
    #[serde(default, with = "kob_protocol::json::field")]
    pub seen_daa: u64,
    /// Stray token UTXOs owned by the order id (§1.2): flagged, never spent by matchers or keepers.
    #[serde(default)]
    pub strays: Vec<TokenUtxo>,
    /// Foreign strays (tokens other than the one of the order, §1.2) with a state the indexer
    /// proved, by token. A keeper that refunds the order may return them to the maker
    /// (`KeeperConfig::return_foreign_strays`).
    #[serde(default)]
    pub foreign: Vec<kob_protocol::build::ForeignStrays>,
    /// A mode-2 order's top-up targets: the maker's live receive UTXOs of the token it buys, with
    /// the order's commitment ([`topup_receive`] picks one per fill).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub receive: Vec<TokenUtxo>,
}

impl ListedOrder {
    /// The state of the order as the KCC-20 kind of the same name. The KRON kinds (`KobAskKron`,
    /// ...) carry the same typed states, so family-agnostic logic matches on this.
    pub fn base_state(&self) -> AnyState {
        self.order.state.clone().into_family(kob_protocol::family::Family::Kcc20)
    }

    /// The state with its token named: an unbound curve takes its custody's token
    /// (`crate::model::bound`). Builders take `order.state` itself.
    pub fn named_state(&self) -> AnyState {
        match self.custody.as_ref().and_then(|c| c.utxo.covenant_id) {
            Some(t) => crate::model::bound(&self.order.state, t),
            None => self.order.state.clone(),
        }
    }

    /// Covenant id of the order.
    pub fn id(&self) -> CovId {
        self.order.utxo.covenant_id.unwrap_or([0; 32])
    }

    /// DAA score of the order UTXO.
    pub fn utxo_daa(&self) -> u64 {
        self.order.utxo.block_daa_score
    }

    /// Whether the order may be listed (§1.2): its state passes `crate::sanity::check`, and a
    /// token-holding order has exactly its custodies.
    ///
    /// The custodies are `AnyState::custodies`, in the order `custody`, then `custody_b`. Each
    /// holds its exact amount of its token, is owned by the order id, and has the KCC-20 extension
    /// commitment the order pins for it (`AnyState::custody_ext`). A repeating `KobIfdAsk` with
    /// nothing left has no custody, and a pair entry holds one or two. Each has borrowing off and a
    /// zero borrow guard, as the builders require of a current template's custody
    /// (`kob_protocol::build::custody_state_ok`, finding R10D-1); a matcher never fills a retired template.
    pub fn custody_ok(&self) -> bool {
        if crate::sanity::check(&self.order.state).is_err() {
            return false;
        }
        // an unbound curve takes only a custody of its own genesis transaction
        if crate::model::is_unbound(&self.order.state)
            && self.custody.as_ref().is_none_or(|c| c.utxo.transaction_id != self.order.utxo.transaction_id)
        {
            return false;
        }
        let named = self.named_state();
        let want: Vec<([u8; 32], i64)> = named.custodies().into_iter().filter(|c| c.1 != 0).collect();
        let have: Vec<&TokenUtxo> = self.custody.iter().chain(self.custody_b.iter()).collect();
        if want.len() != have.len() || (self.custody.is_none() && self.custody_b.is_some()) {
            return false;
        }
        want.iter().zip(have).all(|(&(token, amount), c)| {
            c.state.amount() == amount
                && c.state.owner() == self.id()
                && c.state.is_covenant_owned()
                && kob_protocol::build::custody_state_ok(&c.state, !kob_protocol::build::PINNED_CHECKS_GUARD)
                && Some(c.state.family()) == custody_family(&named, &token)
                && (c.state.family() != Family::Kcc20 || named.custody_ext(token) == Some(c.state.extension()))
                && c.utxo.covenant_id == Some(token)
                && !self.strays.iter().any(|s| outpoint(&s.utxo) == outpoint(&c.utxo))
        }) && self.bought_ok()
    }

    /// Whether the bought-custody is exactly the one the state needs: none unless mode 1 with
    /// `bought > 0`, then `bought` of the bought token, owned by the order, plain with a zero guard, its commitment.
    pub fn bought_ok(&self) -> bool {
        let s = &self.order.state;
        match (s.bought_custody(), &self.bought_custody) {
            (None, None) => true,
            (Some(b), Some(c)) => crate::indexer::delivery::bought_token(s).is_some_and(|want| {
                c.state.amount() == b
                    && c.state.owner() == self.id()
                    && c.state.is_covenant_owned()
                    && kob_protocol::build::custody_state_ok(&c.state, false)
                    && Some(c.state.family()) == want.family
                    && c.state.extension() == want.ext
                    && c.utxo.covenant_id == Some(want.token)
                    && !self.strays.iter().any(|x| outpoint(&x.utxo) == outpoint(&c.utxo))
            }),
            _ => false,
        }
    }

    /// Every token UTXO the order owns and a fill may spend: its custodies and its bought-custody.
    pub fn own_tokens(&self) -> impl Iterator<Item = &TokenUtxo> {
        self.custody.iter().chain(self.custody_b.iter()).chain(self.bought_custody.iter())
    }

    /// The custody of `token`. Pair orders hold custodies of either token, and a KAS kind has one.
    pub fn custody_of(&self, token: &[u8; 32]) -> Option<&TokenUtxo> {
        self.custody.iter().chain(self.custody_b.iter()).find(|c| c.utxo.covenant_id.as_ref() == Some(token))
    }

    /// Extension commitment of the token of the order: the one its state names. An ask's custody
    /// carries it, a sell-first entry names it in its committed exit, and a bid delivers it.
    pub fn extension(&self) -> Option<[u8; 32]> {
        match &self.order.state {
            AnyState::KobAsk(s) | AnyState::KobAskKron(s) => Some(s.extension_commitment),
            AnyState::KobCondAsk(s) | AnyState::KobCondAskKron(s) => Some(s.extension_commitment),
            AnyState::KobBid(s) | AnyState::KobBidKron(s) => Some(s.extension_commitment),
            AnyState::KobCondBid(s) | AnyState::KobCondBidKron(s) => Some(s.extension_commitment),
            AnyState::KobIfdBid(s) | AnyState::KobIfdBidKron(s) => Some(s.extension_commitment),
            AnyState::KobIfdAsk(s) | AnyState::KobIfdAskKron(s) => s.exit().ok().map(|e| e.extension_commitment),
            AnyState::KobCurveAsk(s) => Some(s.extension_commitment),
            _ => self.custody.as_ref().map(|c| c.state.extension()),
        }
    }
}

/// The token family of the custody of `token` of an order.
///
/// For a pair order it is the family its state names for that token, and for a KAS kind the family
/// of the order.
pub fn custody_family(s: &AnyState, token: &[u8; 32]) -> Option<Family> {
    match s.pair_tokens() {
        Some(t) if &t.a.cov_id == token => t.a.family_of(),
        Some(t) if &t.b.cov_id == token => t.b.family_of(),
        Some(_) => None,
        None => (&s.token_cov_id() == token).then(|| s.family()),
    }
}

/// A book: orders that can share a transaction (same token, program, extension commitment and
/// `scale`, `docs/spec/matcher.md` §2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BookKey {
    /// Token family.
    pub family: Family,
    /// Covenant id of the token.
    #[serde(with = "kob_protocol::json::field")]
    pub token: [u8; 32],
    /// Hash of the token program template.
    #[serde(with = "kob_protocol::json::field")]
    pub template: [u8; 32],
    /// Extension commitment of the token.
    #[serde(with = "kob_protocol::json::field")]
    pub extension: [u8; 32],
    /// Base units per whole token of the orders of the book. Their prices are comparable only at
    /// the same scale.
    #[serde(with = "kob_protocol::json::field")]
    pub scale: i64,
}

/// A token market: the books of one token (covenant id, program, extension commitment) at every
/// `scale`.
///
/// Orders of one market can share the token slots of a transaction. A routed pair order trades
/// against the plain orders of its two markets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Market {
    /// Token family.
    pub family: Family,
    /// Covenant id of the token.
    pub token: [u8; 32],
    /// Hash of the token program template.
    pub template: [u8; 32],
    /// Extension commitment of the token.
    pub extension: [u8; 32],
}

impl BookKey {
    /// The market of the book (the book without its `scale`).
    pub fn market(&self) -> Market {
        Market { family: self.family, token: self.token, template: self.template, extension: self.extension }
    }
}

impl Market {
    /// The book of this market at `scale`.
    pub fn book(&self, scale: i64) -> BookKey {
        BookKey { family: self.family, token: self.token, template: self.template, extension: self.extension, scale }
    }
}

/// The book an order belongs to (None for a pair order or an order with no known extension).
pub fn book_key(o: &ListedOrder) -> Option<BookKey> {
    let s = &o.named_state();
    // A pair order quotes token B, not KAS: it belongs to no KAS book (`matcher::pair`).
    if s.is_pair() {
        return None;
    }
    Some(BookKey {
        family: s.family(),
        token: s.token_cov_id(),
        template: s.token_tpl_hash()?,
        extension: o.extension()?,
        scale: s.scale(),
    })
}

/// Everything the matcher and the keepers read from the indexer.
pub trait OrderBookView {
    /// Virtual DAA score the view is synced to.
    fn daa_score(&self) -> u64;
    /// Every listed, live order (all tokens).
    fn orders(&self) -> Vec<ListedOrder>;
    /// P2PK token UTXOs of `owner`: the token inventory of the operator, exported with the
    /// snapshot. The matcher does not trade it.
    fn wallet_tokens(&self, _owner: &[u8; 32]) -> Vec<TokenUtxo> {
        vec![]
    }
    /// One order by covenant id.
    fn order(&self, id: &CovId) -> Option<ListedOrder> {
        self.orders().into_iter().find(|o| &o.id() == id)
    }
}

/// In-memory book (tests, dry runs, snapshot files). It is JSON-serialisable, and
/// `kobd match --book-file` reads this format.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemoryBook {
    /// Virtual DAA score of the view.
    #[serde(with = "kob_protocol::json::field")]
    pub daa_score: u64,
    /// Every listed, live order.
    #[serde(default)]
    pub orders: Vec<ListedOrder>,
    /// P2PK token UTXOs of every owner. `wallet_tokens` filters them by owner.
    #[serde(default)]
    pub wallet_tokens: Vec<TokenUtxo>,
    /// Live orders the indexer proved but does not list: a token outside the allowlist, a carrier
    /// below the listing minimum, an exit of an unlisted entry, and so on
    /// (`indexer::book::unlisted_orders`).
    ///
    /// They are never matched, but the keepers kill, refund and close them, as they do in process
    /// (`BookSource::keeper_only_orders`). A snapshot of the indexer carries them so that a keeper
    /// fed by a `--book-file` serves them too. In JSON they are `keeperOnly`, absent when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keeper_only: Vec<ListedOrder>,
}

impl MemoryBook {
    /// An empty book at `daa_score`.
    pub fn new(daa_score: u64) -> Self {
        MemoryBook { daa_score, ..Default::default() }
    }

    /// Adds or replaces an order (by covenant id).
    pub fn put(&mut self, o: ListedOrder) {
        let id = o.id();
        self.orders.retain(|x| x.id() != id);
        self.orders.push(o);
    }

    /// Removes an order.
    pub fn remove(&mut self, id: &CovId) {
        self.orders.retain(|x| &x.id() != id);
    }

    /// Every outpoint the book references (orders and custodies).
    pub fn outpoints(&self) -> BTreeSet<Outpoint> {
        let mut s = BTreeSet::new();
        for o in &self.orders {
            s.insert(outpoint(&o.order.utxo));
            for c in o.own_tokens() {
                s.insert(outpoint(&c.utxo));
            }
        }
        s
    }
}

impl OrderBookView for MemoryBook {
    fn daa_score(&self) -> u64 {
        self.daa_score
    }
    fn orders(&self) -> Vec<ListedOrder> {
        self.orders.clone()
    }
    fn wallet_tokens(&self, owner: &[u8; 32]) -> Vec<TokenUtxo> {
        self.wallet_tokens.iter().filter(|t| &t.state.owner() == owner && t.state.is_user()).cloned().collect()
    }
}

/// The threshold of a receive UTXO of `maker` with commitment `ext`: owner scheme `0x00`, borrow
/// scheme `0x01`, guard = threshold (8 bytes LE) and 24 zero bytes (bid-delivery-spec §1).
pub fn receive_threshold(t: &TokenState, maker: &[u8; 32], ext: &[u8; 32]) -> Option<i64> {
    let s = t.as_kcc20()?;
    let thr = i64::from_le_bytes(s.borrow_guard[..8].try_into().ok()?);
    (s.owner == *maker
        && s.owner_scheme == kob_protocol::state::SCHEME_P2PK
        && s.borrow_scheme == 0x01
        && s.borrow_guard[8..].iter().all(|b| *b == 0)
        && s.extension_commitment == *ext
        && s.amount >= 0)
        .then_some(thr)
}

/// The receive UTXO a fill of `n` of a mode-2 bid tops up: the largest of the maker's whose threshold
/// is at least `recvThreshold` and below `n`, the lowest outpoint on a tie, so every executor aims
/// at the same one and the maker's holdings converge (`borrow-topup.md` §5).
pub fn topup_receive(o: &ListedOrder, n: i64) -> Option<&TokenUtxo> {
    let (AnyState::KobBid(_) | AnyState::KobCondBid(_)) = o.base_state() else { return None };
    let d = o.order.state.delivery().filter(|d| d.mode == kob_protocol::state::MODE_TOPUP)?;
    let want = crate::indexer::delivery::bought_token(&o.order.state)?;
    let maker = o.order.state.maker();
    o.receive
        .iter()
        .filter(|r| r.utxo.covenant_id == Some(want.token))
        .filter(|r| receive_threshold(&r.state, &maker, &want.ext).is_some_and(|thr| thr >= d.recv_threshold && thr < n))
        .min_by(|a, b| b.state.amount().cmp(&a.state.amount()).then(outpoint(&a.utxo).cmp(&outpoint(&b.utxo))))
}

/// Groups the listed orders of a view by book.
pub fn books(orders: &[ListedOrder]) -> BTreeMap<BookKey, Vec<ListedOrder>> {
    let mut m: BTreeMap<BookKey, Vec<ListedOrder>> = BTreeMap::new();
    for o in orders {
        if let Some(k) = book_key(o) {
            m.entry(k).or_default().push(o.clone());
        }
    }
    m
}

/// The matcher's clock at planning time: the node's virtual DAA score and the UTC wall clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Clock {
    /// Virtual DAA score.
    pub daa: u64,
    /// UTC unix seconds (NTP-synced).
    pub utc: u64,
}

impl Clock {
    /// `t = lockTime = DAA − margin` (§3.3; default margin 5 DAA).
    pub fn lock_time(&self, margin: u64) -> u64 {
        self.daa.saturating_sub(margin)
    }
}

/// UTC unix seconds now.
pub fn utc_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}
