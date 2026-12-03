# Trading on KOB: a guide for users

KOB is a non-custodial order book for Kaspa tokens. You trade from your own wallet in a web page; nobody holds your coins. This
guide walks through the web app as it is today. The labels in quotation marks are the ones on the screen.

**Read this first.** KOB is in **open review**: the specification is not final and its contracts have had no external security review (`SECURITY.md`,
`docs/security/AUDIT-2026-10.md`). Trade only funds you can afford to lose. Testnet-10 coins have no value; use them to learn.

Contents: [1 What you need](#1-what-you-need) | [2 Connect a wallet](#2-connect-a-wallet) |
[3 Find a token](#3-find-a-token-and-read-its-facts) | [4 Buy and sell](#4-buy-and-sell) | [4a Activity](#4a-activity) |
[5 Limit and market orders](#5-limit-and-market-orders) | [6 Partial fills](#6-partial-fills-and-you-may-receive-up-to) | [6a Where bought tokens go](#6a-where-bought-tokens-go) |
[7 Your orders: cancel, refund, renew](#7-your-orders-cancel-refund-renew) | [8 Merge token UTXOs](#8-merge-token-utxos) |
[9 Current status: node and indexer](#9-current-status-node-and-indexer) | [10 Fees: what goes where](#10-fees-what-goes-where) |
[11 Private-key guidance](#11-private-key-guidance) | [12 Create a token, and find one you created earlier](#12-create-a-token-and-find-one-you-created-earlier) |
[13 Backups and local data](#13-backups-and-local-data) | [14 Words you will meet](#14-words-you-will-meet)

## 1. What you need

* A **browser wallet extension on a desktop browser**: KasWare or Kaspire. This is the recommended setup.
* Or, on a phone or where no extension exists, the app's own private key entry (section 11): the **Connect** button opens it by itself when there is no extension. It is for small balances.
* A little KAS on the network the page uses. The header shows it as "Network: mainnet" or "Network: testnet-10", and your wallet
  must be on the same network. Testnet-10 coins have no value; you get them by mining or from a faucet (the repository's x402 example uses
  https://faucet-tn10.kaspanet.io, which sits behind a Cloudflare challenge, so open it in a browser).
* Tokens you hold are not shown by ordinary wallets (they live in covenant outputs). The app tracks them for your key; see "Balances
  the wallet does not show" in section 7.

## 2. Connect a wallet

1. Install **KasWare** or **Kaspire** in your desktop browser. The header has ONE button, **Connect**. With an extension it connects to it; with
   both KasWare and Kaspire it asks which one. With no extension (every phone browser) it opens the private key entry straight away, with no menu
   and no "no wallet detected" step. Extensions can take a few seconds to appear after the page opens: press **Connect** once they have.
2. Press **Connect** in the header and approve in the wallet popup. The header then shows your address with the wallet's icon ("Connected with:
   KasWare" is its tooltip) and the button becomes **Disconnect**.
3. Check the network. If your wallet is on another network than the page, you see "Wrong wallet network: trading is blocked".
   Switch the network in the wallet; nothing can be signed until they match.
4. **Cancelling needs a wallet that can sign a contract input.** KasWare, Kaspire and the private key entry are known to do it.
   For a wallet the app does not know, it asks once, before the first order, to "Sign a test cancel": a made-up cancel that is
   never sent. If that wallet cannot do it, the app says "{wallet} cannot cancel orders" and refuses to place orders with it (an
   order you cannot cancel would end only by a fill or by refund after expiry): use KasWare or Kaspire.

If you switch account in the wallet, the page reloads your balances and orders for the new account and resets any order form that
was open. If the wallet locks or disconnects the site, the session closes ("no longer exposes an account"): unlock it and connect again.

**Phone, iOS, Firefox.** Extension wallets do not run in phone browsers. The **private key** entry checks that you really see what
you sign, and it needs a browser feature (IntersectionObserver v2) that Chrome on Android and desktop Chromium browsers have, but
**iOS browsers and Firefox do not**. There **Connect** says why in text ("This browser cannot use the in-page
private key signer ... Use Chrome on Android, or open this page on a desktop with an extension wallet"). Section 11 covers the key.

Kastle is off by default and not supported; the Settings switch "Offer the Kastle wallet" is experimental (Kastle cannot sign
covenant inputs reliably yet).

## 3. Find a token and read its facts

**Market** (the first page) lists the tokens. Search by ticker, name or covenant id ("Ticker, name or covenant id"). A token is
identified by its **covenant id**, a 64-character hex string; the ticker is only a label that anyone can pick.

* **Pages.** "Rows" sets how many rows a page shows (20, 50 or 100); ‹ and › turn the pages and the line between them says where you are ("1–20 of 48"). The search looks
  through every page. A new sort, search or size starts at the first page.
* **Pairs.** "Pair" opens a token pair: choose two tokens, searching by ticker, name or covenant id, and the pair's page opens. Each choice shows the short id, because
  tickers are not unique.
* **Favorites.** The star on a row, on a token's page and on a pair's page keeps it in your favourites; "Favorites" next to the search shows only those, tokens and pairs.
  They are kept in this browser, per network, by covenant id. They change nothing else: nothing is sent anywhere.
* **Same ticker, different token.** If two tokens the page shows share a ticker (look-alike letters count), a token's page says "Another
  token uses this ticker — check the covenant id". The list marks nothing: each row has its own fingerprint and shows the start and end of the id, and the token page the full id with a
  copy button. Compare it with the id the token's own project gave you.
* **Tokens without a name.** A token that has no ticker and declared no decimals is hidden behind "Show N token(s) without a name".
  A search or a pasted covenant id finds it anyway. A token the list does not show can be added with "Add a token by its covenant id" (paste
  its covenant id, "Look up"); the indexer lists a token only after its first order was placed.
* **Declared by its creator.** A name that is not in the page's registry comes from the token's own on-chain record (KCC-23). The
  page shows it like any other token (no mark: this is the normal case of a token the registry does not list); the token page's "Status and checks" section says it is "declared, bound by ancestry": a declaration recorded on chain with the token (whoever funded the coin its creation spent chose it), which nobody has checked. KOB keeps no list of good tokens and
  decides nothing about any token.
* **Names and icons from kascov.io.** KOB keeps no list of tokens of its own. The Market list is completed from the public
  explorer kascov.io: it adds the tokens of a program this build trades on this network that no order has named yet (they read
  "no orders" and sit after the others), and gives a token its **name, ticker and icon** where KOB has none. These are what the
  token's creator claimed in its creation record, and the page says so: "name from kascov.io (declared by its creator)". Nobody
  has checked them, and kascov.io's own ratings are not used. KOB's own ticker and decimals always win: if kascov.io says
  something else you see a small note ("kascov.io says FAKE", "kascov.io says 2 decimals, KOB uses 8"). Supply, decimals,
  prices and orders still come from the chain and the KOB indexer, never from kascov.io. If kascov.io cannot be reached the list is
  what the registry and the indexer give, with a short "unavailable" line.
* **Icons and logos.** A picture from kascov.io is shown only if its bytes match the fingerprint (SHA-256) the creator committed to in the token's creation
  record; the app fetches it itself, checks it and shows its own copy. A token with no such picture (one made on KOB's Create page, for example) shows
  the **logo address its creator gave**, loaded by your browser straight from there: an `ipfs://` address through a public gateway (its bytes are compared with the address
  where that is possible), an `https://` address as a plain image titled "Image from the creator's site, not checked" (that site sees your IP address and when you looked,
  and its owner can change the picture later). If the creator also recorded the picture's fingerprint (SHA-256, `image_hash`), the app compares the picture with it when the
  site lets it read the file: a match is shown as checked, a different picture is not shown (a letter and the note "The picture at this address does not match the hash in the
  token's creation record" instead). On the **Create token** page you can pick the logo file: your browser computes the fingerprint (the file is not uploaded; no SVG) and it is
  written into the creation record, where it cannot be changed later. KOB stores no pictures. Otherwise, or if the picture cannot be fetched, you see a coloured circle with a letter.
  Pictures load only for the rows on the page. Settings > "Token names and icons": **"Load token icons"** (on by default) turns all of this off (letters only, no image
  host is contacted); **"Load token logos from creator sites"** (on by default) turns off only the creators' addresses.
* **Report a logo.** In a token's details, **"Report logo"** asks for a reason (illegal content, impersonation, something else; no text) and hides the logo for everyone
  until the operator of the indexer has reviewed it ("Logo hidden after a report"); the dialog also links to a GitHub form that does the same. If the indexer cannot be
  reached, logos show.
* **Who sees what.** Icons: kascov.io sees your IP address (it also answers the list itself, and holds the checked copies); for a token without one, the creator's site or the IPFS gateway sees it; transactions: the public Kaspa node you submit through sees them; browsing: the host's
  indexer serves what you view.
* **Not tradable.** "{ticker} cannot be traded in this app" / "Not tradable in this build" means the token's program is one this
  build does not support. You can still see balances and orders.

**Token fact badges.** Wherever a token is shown (list rows, the token page header, next to the order button, each token of a pair)
the page prints badges. A token shows **no status at all** by default: the page prints only its kind ("KCC-20", "KRON"), the one **High risk** chip when it applies, and the existing warning lines (a failed genesis check, freeze or seize powers). Every other fact is in the "Status and checks" section of the token page (collapsed; tap it open; the pair page has one for each token): "Genesis verified", "Verified by kascov", "Genesis not verified" (the check could not run, or has not run) with its reason, "declared, bound by ancestry", a capped public mint, "Can blacklist". The rows below are those facts (derived from the chain or the token program, or the result of KOB's own genesis check; not a rating). The market list also explains them in its legend. The one chip:

| Badge | What it says |
|---|---|
| Genesis verified | (Only in "Status and checks".) KOB checked the token's creation itself, in this app, when you opened its page: every output created with the token is an instance of its token program, so nothing was minted outside the program at creation. KOB's own fact (it says nothing about mint powers the program itself gives; see the other badges). |
| High risk (warn) | One chip, shown only when the token's own facts let someone create more of it, or freeze or seize balances: KOB's own genesis check failed, a mint authority is confirmed to still exist (live), a verified genesis holds a minter with no cap, or the program can freeze or seize. Tap it for the reason (the sentences of the rows below). It is derived from confirmed facts only (an unverified or unchecked possibility is no High risk), never from a per-token text, and is not a rating: a token without it is not vouched for. Public mint with a cap, "Can blacklist", a program pending review and a creation that could not be checked are not High risk. |
| Genesis check failed | KOB's own check of the creation failed (it is a reason of High risk, no chip of its own): the creation data does not match the token's covenant id or its scripts, or an output created with the token is not an instance of its program (units minted outside the program may exist). A warning, shown even if a third party says the token is verified. |
| Verified by kascov | (Only in "Status and checks".) A third-party remark in the market list, not KOB's own fact: the explorer kascov.io says it checked the token's history, and KOB has not checked it itself yet. Opening the token page runs KOB's own check, whose result replaces this chip. |
| Genesis not verified | (Not shown as a chip, only in "Status and checks".) The token's creation was not checked against its token program, so units minted outside the program may exist. On a token page, after KOB tried and could not, a short reason follows ("history not available", "program not supported", "sources unreachable"). |
| Mint left | (Only in "Status and checks"; High risk instead when the mint is unbounded.) For a token whose creation set up a public mint: how much anyone can still create, so that "verified" is not read as a fixed supply. "Mint left: N" when the creation's public minter has not been used yet (according to kascov.io); "Mint left: up to N" when it has been spent since (some may be minted already; KOB does not trace how much is left). |
| Live mint authority | (A reason of High risk, confirmed by the registry's creation record or the indexer.) A mint authority still exists: whoever holds it can create more of this token. |
| Mint authority | (Only in "Status and checks"; never High risk by itself: it is a power of the program, which every KRON token has.) Its program has a mint authority; whether one is still live was not checked, or the creation record says none is live, or it is live (then High risk says so). |
| Public mint | (Only in "Status and checks".) The token's program lets anyone create more. |
| Can blacklist | (Only in "Status and checks".) The program lets the issuer block addresses from moving the token. |
| Freeze or seize | (A reason of High risk, with its own line in the page.) The program can freeze or seize balances; escrowed orders can fail or be lost at the issuer's discretion. |

**How KOB's genesis check works.** When a token page opens, KOB asks the public history for the token's creation (once per token and session, in
your browser; the market list asks for nothing extra): the token's file on kascov.io first, the Kaspa REST explorer (api.kaspa.org, api-tn10.kaspa.org) only
when that is not enough. The data source only supplies bytes. KOB recomputes the token's covenant id from them and checks every output created with the token
against its token program, with the same rules as `kob registry verify-genesis` (an unspent TokenSeed of the public-mint app is rebuilt from the creator's key and
class and then checked against its hash), so a wrong, incomplete or tampered answer can make the check fail but never pass. If the history cannot be had (an
output of the creation that nobody has spent hides its program until it is spent, typically a launchpad curve cell, or no source still has the history), the token shows no status chip, and "Status and checks" says "Genesis not verified" with the
reason. A copy of the evidence of a token that verified is kept in this browser to avoid asking again; it is verified again each time and never trusted.

On a token page the line under the pair selector has the kind chip and, when it applies, the High risk chip (a tap opens its reason; the order ticket opens the facts High risk states on a tap too). The token-family chip ("KCC-20") has the token program with its review status and, for a token the registry does not list,
where its decimals come from as its tooltip. The header itself is one short covenant id with a copy button, the name, the link to kascov.io and "Live"; the full id and the decimals are in the token facts at the bottom of the page. A real warning (issuer
powers, a cross-check problem, a decimals conflict) is a line in the page. In the market list a badge shows its sentence as a tooltip, and the
legend above the list ("What do the badges mean?") opens every sentence, which a touch screen without tooltips needs. A token
without badges is not thereby safe: the badges only report what could be checked.

## 4. Buy and sell

Open a token. The page shows the order book (asks above, bids below), a price chart, the depth chart and the **Trade** panel with the
order ticket, and under them the market's **activity log** (section 4a). On a phone, the "Trade" button jumps to the ticket.

* **Buy** pays KAS and receives the token. **Sell** gives the token and receives KAS. Pick it with the **Buy / Sell** switch.
* Prices are in KAS per whole token. The price is rounded to the market's price step "in your favour" and the page tells you when it
  rounded.
* A click on a price in the book fills the ticket's price only; the ticket keeps the Buy or Sell side you chose.
* The **flip** button next to the pair title shows the market the other way round (tokens per KAS). Buy and Sell then refer to KAS.
  The transaction built is the same.

**The steps.**

1. Choose the **Order type** (Limit or Market to start; sections 5).
2. Enter the **Amount**. Under "Available ..." the page shows the balance the order spends; pressing that figure fills in the
   largest amount your balance allows ("Max"), after carriers, network fees and a small reserve. Under the box one muted line says what
   the amount costs (a buy) or yields (a sell) in the other asset, from the node-confirmed book: "≈ 110.55 KAS · max 113.87 KAS" (a buy, with the
   slippage the order allows and the fee), "≈ 110.55 KAS · min 107.23 KAS" (a sell), one value when the two are the same, "book covers only 40 TUSD"
   when the book is too thin, "—" when there is nothing to say. The slider under it works in percent of Max, the width of the ticket, with the
   labels 0 / 25 / 50 / 75 / 100 % under it (press one to set it); the thumb snaps to them within 3 % while you drag, a bubble reads the value,
   the arrow keys move it by 1 % and Page Up / Page Down by 25 %.
3. For a limit order enter the **Limit price**.
4. Press the order button, labelled with what it does, for example **Buy Limit** or **Sell Market order**.
5. The app re-checks everything silently (wallet account and network, your coins on the node, the built transaction). If something
   makes the order wrong or impossible it stops with one line of text and **nothing is sent**.
6. Then you see the **final confirmation**, the one place with all the details: what you pay and receive, "Locked in orders", the
   "Network fee", and the order's terms (price, tip, time in force). The wallet's own popup will not show these details, so read
   this table. With an extension wallet press **Continue in wallet** and approve in the wallet popup. With the private-key option,
   the table is in the signer frame and its **Approve** button signs.
7. A status line under the button follows the order: "Approve in your wallet...", "Sending...", "Submitted, waiting for a block",
   "Accepted by the network", with a link to the block explorer. If the wallet does not answer, nothing was sent; try again.

**Notes next to the order button.** The app warns in one-line notes. They never stop the order and need no click; only errors
disable the button. You may see:

* "Your price is N% through the market ... Check for a typing error." A limit sell at 0.0025 instead of 0.025 would otherwise sell
  into every bid.
* "The book shows X per token, the last fill Y (N% apart) ... check the price before signing."
* "A slippage of N% can fill far from the market price."
* "This day order ends by 00:00 UTC, within N minutes."
* "Your limit crosses the market: it fills immediately as a taker at your limit; the matcher keeps the difference ..." (section 5).
* Notes of the stop and take-profit orders: the market is already beyond your stop (it arms on the next qualifying trade), a
  take-profit that crosses the market fills at once, and "The genesis of {token} is not verified" for a stop on such a token (a
  stop is armed by trades; trades of units minted outside the program could arm it).

If a red error line shows instead, it names what is missing, for example "Not enough KAS: needs X, you have Y (short Z)" or
"Not enough tokens". A self-trade is refused ("This order would trade against your own order"): cancel the other order first or
change the price.

## 4a. Activity

The **Activity** tab lists what happens on KOB, one row per transaction, newest first, as it happens: a type icon, the market (one token
icon for a token's KAS book, two for a pair), the transaction id, the wallet of the order owner the row is about (a fill names both orders'
owners, `A ⇄ B`, when it crossed two KOB orders), the amount and its KAS value, the price in KAS, the confirmations (a pie that fills up to
100 DAA, then ✓) and the time. A click opens the transaction on the network's explorer (kaspa.stream, tn10.kaspa.stream on testnet-10) in
a new tab. The same log sits under every token and pair page, showing that market; "All activity →" opens the Activity tab, which shows
every market.

* **Vis** chooses what is listed: placed orders and fills; All / Orders (signed by the order owner) / Executions (sent by an executor);
  "mine only" with a wallet connected. The choice is remembered in this browser.
* "Rows" sets how many rows a page shows (20, 50 or 100; remembered separately for the Activity tab and for the token and pair pages). A new
  row pushes the oldest one off, and ‹ and › reach the newest 100 rows: 5 pages of 20, 2 of 50, 1 of 100.
* While the list is paused (⏸), or the pointer or the keyboard focus is in it, or an older page is open, new rows wait behind a "+N new"
  pill, so a row never moves under a click. The pill leads back to the first page.
* Not listed yet: cancels, amends, refunds, kills, expiries and stop arms. The indexer records them per order only; they join the log
  with an indexer update. Which executor sent a fill is not recorded on chain in a form the indexer keeps, so the log shows roles, not
  executors.
* In standalone mode the log keeps the rows it had read from the indexer and adds what the page sees on your node.

## 5. Limit and market orders

**Limit.** "Rests at your price; fills at that price or better." It sits in the book until it is filled, you cancel it, or it
expires. Under **Lasts** choose:

* "Good till cancelled (90 days)": the default. It lasts 90 days from placement. Renew before day 85 in My orders (section 7).
  After expiry anyone may refund it to you.
* "Good till a date": you choose the date (maximum 90 days).
* "Day (until 00:00 UTC)": it ends by 00:00 UTC; the page also shows the time in your local zone. The refund follows shortly after.

Advanced options of a limit order: "Priority tip", "Minimum fill", "Start at (optional, local time)", "If it crosses the book
now" and "Fills to fund (optional)". "Ladder" places several limit orders at stepped prices; each is its own order and you sign
each transaction in turn (stopping keeps the levels already placed).

*If your limit crosses the book* (a buy at or above the best ask, a sell at or below the best bid), the default
"Fill now from the book (default)" takes the resting orders at their prices yourself, with no executor, and rests whatever is left
at your limit ("Your limit crosses the book: it fills now from N resting order(s) at their prices. No executor; you pay only the
network fee."). "Auction to my limit" fills it as a taker through a short auction from the best price to your limit, then rests the
rest. "Plain limit" fills at your limit price; the matcher keeps the difference. "Refuse" rejects it. On a pair market there is no
direct fill: a crossing pair order uses the auction.

**Fill now, or an order for executors.** Executors are independent programs that anyone may run; they fill the orders in the book
for a tip. On a KAS market, Advanced > "If it crosses the book now" decides who fills an immediate order:

* **Limit** and **FOK**: "Fill now from the book" is the default. Your wallet takes the resting orders at their prices in its own
  transaction (a FOK all in one transaction or nothing). No executor is needed. What the book cannot fill now is rested (a limit) or
  not placed ("What the book cannot fill now (...) is not placed.").
* **Market** and **IOC**: "Send an order for executors (default)". The order goes on chain and an executor fills it (a market order
  through its auction, within your slippage). "Fill now from the book" is one choice away.

An order for executors fills only while an executor runs. If none does, it is not filled: it expires at the end of its life and its
escrow waits for a refund ("expired: refund pending", section 7). Anyone may send that refund; with no executor running, press
**Refund** in My orders or keep the automatic refund on with the app open. A resting limit order can still be filled without an
executor, by another user's Fill now.

**Market.** "Fills now in a short auction, never beyond your slippage; the rest is returned." The price moves from the best price
toward your worst price over about 20 seconds. **Slippage allowed** (default 3%) bounds the worst price against the best price now.
The confirmation shows the "Expected price (auction start)" and the "Worst price (all-in)". Anything that is not filled is
returned to you.

The best price a market or close order starts from is not taken on the indexer's word: before the order is signed, the app asks your Kaspa
node whether the orders at the top of the book really exist (unspent, with the price and amount the book lists). An order the node does not
hold, for example one that was just filled or one an indexer made up, is left out and the order starts from the best order that is there; the
ticket then notes "... order(s) the indexer lists on the ask side are not on the node as listed ...". You do nothing: there is nothing to
tick, and when everything matches nothing is shown. If the node cannot be asked, the order is not placed ("Node not answering").

One transaction takes at most as many counterparties as the token program has token input slots (3 on KOB's default token program), so a
large market order against many small orders can fill only in part. Under Advanced, **Fills (transactions)** lets a market order
keep trading across several transactions for its short life (default 1). The ticket shows how many fills the visible book needs.

Other order types exist (IOC, FOK, stops, take-profit, OCO, IFD, IFO, TWAP, DCA, Dutch). Their help text is in the ticket, and
`docs/spec/order-types.md` defines them. Stops arm only on a trade that a matcher uses, never on a quote or a chart touch, so a
stop can trigger later than the chart suggests and it has no guaranteed price.
A TWAP or DCA slice, or any resting order, worth less than half the listing minimum (0.5 KAS by default) to a taker is not shown in the public book, though executors still fill it; the ticket's "?" flashes once when the order you enter is such, and its help says so.
A stop can also be triggered by someone's own trade: use a tight band and a larger trigger size (`docs/spec/matcher.md` section 4.3).

**Small orders and slices are not shown in the public book.** An order that one fill can take less than half the listing minimum
from (0.5 KAS by default) is not shown in the public book, depth or statistics: a TWAP or DCA order whose slice is worth less than
that, a bid whose escrow is mostly its delivery carrier (for example a bid buying 0.2 KAS of tokens with the default 1 KAS
carrier), an auction whose floor (a Dutch ask) or start (a rising bid) is worth less, a curve whose smallest fill is. It is still
listed and still filled by executors, and it stays in your own orders list. A client can ask for it with `include_dust=true`.

## 6. Partial fills, and "You may receive up to"

An order is filled by whoever matches it (a matcher), and it can be filled in several steps. A limit order that is filled in
part shows the status "partly filled" in My orders, and the rest stays in the book at the same price. "Fills (n)" under an order
lists each fill (time, amount, price, what you received, the transaction) with the average price. Only the last fill may be
smaller than the order's **Minimum fill**, so tiny fills cannot eat your carriers.

**Buying is a KAS budget.** A buy escrows KAS, not tokens. The escrow covers the amount you typed at your limit (or worst) price,
plus a delivery carrier for each fill (section 10). A carrier that a fill does not need is spent on more tokens, at your worst
price or better. The confirmation therefore says:

> You may receive up to ... more than the amount the budget was sized for: a buy is a KAS budget, and the carrier of a fill that
> does not happen buys more tokens, at the worst price or better. You never pay more than the budget.

So with a multi-fill market buy you can end up with a little more than you typed (on testnet-10 a buy of 0.6 delivered 0.6676).
You never pay more than the budget shown, and the price still never goes beyond your worst price.

## 6a. Where bought tokens go

A buy order that delivers KCC-20 tokens has three delivery choices (ticket, "Advanced options", "Bought tokens"). Each fill separately is the default; Settings can change the default for all your buys:

| Choice | What happens |
|---|---|
| Each fill separately | The default. Every fill sends its tokens to you as a new token UTXO. Always used for market, IOC and FOK orders, KRON tokens and repeating orders. |
| Collected, sent at the end | Optional, for a "Good till cancelled" buy (ticket "Advanced options", or Settings for every buy). The order keeps what it buys; you get one token UTXO when the order ends or is cancelled. |
| Added to one UTXO | Optional, in the advanced settings. A matcher may add the tokens to your receive UTXO and keeps a small tip you set; it needs a minimum fill larger than your threshold. |

While an order collects (only if you chose Collected), the tokens show as **Bought tokens** ("held by the order"), counted as yours. Press **Claim** to take
them now (also "Claim and sell", "Claim and merge"); the order stays open. A cancel or a refund also sends them to you.
While the indexer is down you can still cancel a Collected order: the app looks for it and for its collected tokens on the node,
and the cancel sends you both. The search is bounded (2,000 possible states per order), so after many fills of uneven amounts the
app may not find it and shows it as unknown; it can be cancelled once the indexer is back, or with the command line (`kob recover`,
which tries at most 200 states, with `--amount-left` if you know the amount left).
**Claim** needs the indexer.

## 7. Your orders: cancel, refund, renew

**My orders** lists your orders and positions in three tabs: "Active", "History" and "All". It works even when the indexer is down:
orders then come from your records in this browser and from the node ("Indexer unreachable: orders come from your records and the
node; status and fills may be missing"). The app reads at most 1,000 of your orders from the indexer (5 pages of 200); the list has no
"older orders" control, and "Export fills (CSV)" covers only what was loaded. Keep your own copy of the CSV and of the backup
(section 13) if you trade a lot.

Status words: open, partly filled, filled, cancelled, refunded, expired (IOC/FOK), closed.

* **Cancel.** Press **Cancel** on an order. It costs a small network fee. Your tokens or KAS, the carriers and any stray tokens
  return to your wallet. "Cancel all (n)" cancels every order, grouped into as few transactions as possible; you sign each in
  turn. "A fill confirmed before your cancel wins; the cancel then fails and nothing is lost." Only you can cancel your order.
* **Amend.** **Amend** changes price, amount and so on as one cancel-and-replace transaction. After an amend with a new price,
  the order trades at exactly that price from then on. An order that was resting as an auction (a limit that crossed the book
  when it was placed, a Dutch sell, a rising buy) becomes a fixed-price order at the new price, and the screen shows the price
  it trades at before and after. In `kob replace`, a new price that crosses the book is refused (`--crossing limit` keeps it
  and fills at your price).
* **Refund.** An order that has expired ("expired: refund pending") can be refunded by anyone to its maker, who gets the escrow
  back (the refund tip goes to whoever sends the refund). Press **Refund** yourself, or tick "Refund my expired orders
  automatically while the app is open (no signature; you keep the refund tip)". An order whose escrow no longer covers one
  minimum fill is hidden from the book; "Refund the KAS" gets it back.
* **Renew.** A "Good till cancelled" order lasts 90 days. "Renew before {date} (day N of 90)" warns you; press **Renew**
  (the new order is good for another 90 days from now).
* **Stray tokens.** Tokens sent to an order from outside are not liquidity. "Sweep strays" returns them and keeps the order open;
  a cancel returns them too. Once an order closes, its strays are lost for good. Only the order's own token sent to the order
  itself is kept for you this way; another token, or a send to the order's script (P2SH) address, can be taken by whoever next
  fills or refunds it. Never send tokens to an order or a lock address.
* **With the command line (`kob`).** `kob cancel <id>` returns the custody the order's state pins (whatever an indexer
  names), a collected buy's bought tokens and every stray the node shows. When a stray cannot go in the same transaction
  (another extension commitment, or more than the token program's inputs), the cancel is refused and says to run
  `kob sweep <id>` first: the order stays open and the strays come back. `kob cancel <id> --abandon-strays` cancels anyway
  after naming each stray it leaves behind, which is then lost for good. `kob replace` refuses the same way while the order
  owns strays of other tokens or of another extension commitment. `kob recover --from FILE --cancel` cancels from the node
  alone; the node cannot list strays, so the ones it does not know of are lost with the order. Where the node shows no
  custody of the state the order pins, nothing is built.
* **Older contract versions.** A contract change gives new orders a new contract version; an order you placed before keeps its own
  until it ends. Nothing fills it any more, arms or trails its stop or runs its exits. An order of a version this app still knows is
  marked "older contract version — cancel only": its terms are shown, **Cancel** (and "Cancel all") returns its tokens, carriers,
  strays and KAS to you, and the signer says "Cancel an order under an older contract version (cancel only)". Amend, Sweep and Refund
  are not offered for it: cancel it and place it again. An order of a version this app does not know is marked "older contract version"
  without a Cancel button; cancel it with the KOB release it was placed with.

**Balances the wallet does not show** (top of My orders) lists free tokens, tokens "In your orders", strays, "Free KAS", "KAS
locked in orders" and "KAS on your token UTXOs": every token UTXO carries KAS (its carrier and, after a buy, a price
improvement or unspent budget of less than 1 KAS). That KAS is yours; a merge, a sale or a transfer frees it. When a buy ends,
the KAS it did not spend beyond the delivery carrier comes back to you as a plain KAS output of its own (from 1 KAS up): a
market buy's unused slippage headroom and the unfilled rest of an IOC buy arrive as free KAS in the same transaction.

Notifications (the bell in the header) are off until you turn them on in "Notification settings": fills, partial fills, stops
armed or triggered, expiry soon, refunds. They are worked out in this browser while the page is open. Nothing is sent to a server.

## 8. Merge token UTXOs

Your tokens sit in token UTXOs (outputs). One transaction can spend only a few of them (3 on KOB's default token program). After many
small buys, or a resting order filled in many parts, you may hold more, and a sale then needs them merged first.

* In **My orders**, under Balances, press **Merge all**. Its tooltip gives the number of UTXOs and roughly how much KAS the merge frees,
  for example "Merge your 30 UTXOs of this token into one: about +59 KAS back".
* A confirmation says what the merge takes before anything is sent: "Merge your 30 ... UTXOs into one: 15 transactions, one after the
  other, each approved in your wallet (15 approvals)", and how much KAS of their carriers returns to your wallet after the network fees.
  Each transaction is approved in your wallet on its own; no wallet signs several at once.
* If you reject one, or one fails, the merge stops there. What was sent stays merged; press **Merge all** again to merge the rest.
* On the order ticket, when a sale needs more UTXOs than one transaction takes, the order button reads **Merge, then sell** and a
  note above it says how many merge transactions come first, one wallet approval each. It merges only as much as the amount needs,
  then shows the sale's own confirmation as usual (the price may have moved meanwhile). A ladder or a pair order still asks you to
  merge in My orders first. A merge never touches an open order's escrow.
* The same applies to KAS: if "Your KAS is in too many small coins (UTXOs)", KOB cannot merge KAS. Send your KAS to your own address
  from your wallet to merge it, or place a smaller order.

## 9. Current status: node and indexer

The header is one row: the logo, the tabs (Market, My orders, Create token, Settings), a status dot, the chip "testnet-10 · open review", the **Connect** button (**Disconnect** and the address once connected), the theme toggle and the bell. On a phone the tabs, the theme toggle and the status are behind the menu button (it closes when you open a page),
the chip reads "tn10 · open review" and the one **Connect** button does what it does on a desktop. The status dot is green, amber or red for the
worse of the **Node** ("reachable", "unreachable", "checking...", with the DAA score) and the **Indexer**; press it (or hover it) to read both. A
problem is never only a dot: the bell turns amber for a warning and red for an error, and its dialog lists under "Current status" what holds now, as listed
below (with the other conditions: settings that were ignored, test mode, the token registry, wallet changes and errors, and the open review notice until you
dismiss it). An entry leaves by itself when its condition ends; Clear does not touch it, and it is there with the notifications off or no wallet connected.
Only a wallet on another network than the app stays at the top of the page, as one line: press it for the whole text.
The indexer is the server that lists the book, trades and order status; the node is a Kaspa node that gives balances and takes
your transactions.

**What the app cannot check for you.** Before you sign, the app asks the node about every order it is about to trade against, so an
order the indexer invented cannot be traded. It cannot see an order the indexer left out: a market, close or streaming order starts
from the best price the indexer shows, and a dishonest indexer could hide better ones. A limit order is not affected, because its
price is the one you typed. For a token your wallet does not hold and no registry entry pins, its token program comes from the
indexer: a wrong answer makes a buy order that cannot fill. Its KAS stays locked in the order until you cancel it or it is refunded.
What that costs is bounded by the network fee and the refund tip
the confirmation shows. If you do not want to rely on someone else's indexer, run your own Kaspa node and your own indexer
(`kobd --indexer`, [ops/executor-quickstart.md](ops/executor-quickstart.md)) and enter both under Settings, "Servers (advanced)".

| You see | Meaning and what to do |
|---|---|
| "Switching to your node…" | The indexer just stopped answering. With the standalone fallback on (the default) the page switches to standalone mode at once (below); the ticket says the same for that moment. |
| "Trading through your node since hh:mm" | The indexer cannot be used (down, more than 2 minutes behind the chain, without its node or on another network), or you switched standalone mode on in Settings. The page follows your Kaspa node itself; see "Standalone mode" below. The bell also has one notification when the page switches to the node, and one when it is back on the indexer. |
| "Order book data may be out of date" with "The indexer cannot be reached" | Only with the standalone fallback off: books and order status may be old or missing, and placing new orders waits until an indexer answers. **Cancelling your orders still works** (from your records and the node). |
| (command line) `kob cancel` says "the order's covenant id owns N token UTXOs this cancel cannot take" | Run `kob sweep <id>` first, then cancel; or `kob cancel <id> --abandon-strays` to give those UTXOs up for good. With no indexer, `kob recover --from <backup or export file> --cancel` cancels from your file and the node. |
| "The indexer is behind the chain by ..." | Prices and status may be older than the chain. |
| "The indexer is ... behind the chain. Do not trust the book shown" | Orders may already be filled or cancelled. Wait or use another indexer (Settings). |
| "The indexer is catching up" / "starting" | Data is incomplete for a while. |
| "The indexer lost its connection to the Kaspa node" | Its data is frozen until it reconnects. |
| "The indexer reports a gap in its data" | Order status may be wrong until it recovers. |
| "The indexer serves another network than this app" | Its data is ignored for trading. Fix the indexer URL in Settings. |
| "No indexer is configured" | No book and no order history. Set an indexer URL in Settings. |
| "No connection to a Kaspa node" | Balances, DAA time and sending are unavailable. Check the node URL in Settings (a `wss://` node of the right network, with its path). With no node URL the page asks the Kaspa SDK's public resolver; if none works it says so. After about 25 seconds the status says "unreachable". |
| "Using backup indexer <host>" | The site's main indexer is down, not ready or on another network, so the book, prices and orders come from another indexer the site lists. The entry goes away by itself within a minute or two of the main one coming back. If it adds "History may be incomplete", that indexer started late: the live book is right, but charts and older orders can be missing. Other indexers keep cross-checking prices where there are any; with none left, the footer says "single indexer". |
| "Single indexer, not cross-checked" | Only one indexer is configured. With two or more, token powers, price scales and best prices are cross-checked and a disagreement is shown ("Indexers disagree": check the covenant id and price yourself). Independently of this, the top of the book is always checked against your node before a market or close order is signed (section 5), so even one indexer cannot invent the price such an order starts from. |
| "Deep chain reorganisation" badge | The chain replaced many blocks; the data was refreshed and recent confirmations may have changed. |
| "Node saved in this browser ..." / "Indexer saved in this browser ..." | A node or indexer chosen in Settings overrides the site's default. If you did not set it, reset it ("Use the site's servers"). |

A book marked "stale since hh:mm:ss" is the last good book; the latest indexer answer was late or failed.

The dot in the network chip of the header says whether trading works: **green**, through the indexer; **yellow**, through your node
(standalone mode), a backup indexer or an indexer behind the chain, or while the page switches to your node; **red**, your Kaspa node cannot
be reached (nothing can be read or signed), or the indexer is down with the standalone fallback off. Its tooltip and the chip's panel say
which.

### Standalone mode: the market from your node

When the indexer cannot be used, the page does not show an empty market, and it does not wait: the first read that finds the indexer down
starts the switch (one more look a second later, so a single lost answer does not). It follows the new blocks of the Kaspa node it is connected to,
reads the KOB orders placed in them (the same placement records the indexer reads, checked the same way) and follows them through the
transactions that fill, amend or cancel them. **No other server is asked**, and no one else is trusted: every order is checked on your node
before it is listed (its output must exist, unspent, at the script its terms produce under the contract templates this app pins), and an
order you take is checked again exactly as in section 5 before you sign.

What it shows, and its limits:

- **The book the indexer listed stays.** The page keeps the resting orders of the markets it read from the indexer (read beside the book,
  at most once a minute). Switching, it starts its book from them: each one is asked on your node at once, and one the node no longer holds
  (filled or cancelled while the indexer was away) leaves the book; a block that fills, amends or cancels one moves it like any other order.
  A market order is planned against these orders, and every order it takes is checked on the node again before you sign. An order placed
  while the indexer was away and before the page followed the blocks is not seen. A page that read no book of a market from the indexer (standalone
  mode on from the start) has only what your node showed: its book says "orders seen since hh:mm".
- **Your own orders** from this browser's records are listed and checked on the node. Records from another device or browser are not here
  (import a backup, section 13).
- **Only plain limit orders** rest in this book: asks and bids that are good till cancelled, without a price auction, worth at least 1 KAS
  (an order the indexer listed keeps the indexer's verdict).
  Stop and take-profit orders, if-done entries, IOC / FOK orders and pair orders are not listed. A partially filled order is followed when
  the app can derive its new state from the fill; when it cannot, the order leaves the book until the indexer is back.
- **What the page already read from the indexer stays.** Going standalone, by the switch in Settings or by the automatic fallback, does not
  empty the page. What it had read from the indexer in this session is kept, as it was read: the price chart's candles, the last price and
  24 h figures and the trades of the markets it loaded, the activity log's rows (once the log had been on screen), and the token list with the
  facts of each token (so an open-list token such as TUSD, whose decimals come from the indexer's market scale, stays listed with its market
  page, its Trade tab and its ticket, trusted exactly as before the switch). What your node shows after the switch is added: a fill becomes
  a new trade, a new candle (or joins the last one) and a new activity row. Nothing on the page marks it (the header's dot is yellow). Fills
  between the last indexer read and the switch, and anything older than what the page had loaded, are not there: the node cannot supply them. The 24 h figures add the kept figures to what the node saw since, so they cover up to 24 h before
  the last indexer read and nothing older; 24 h after that read only the last price is kept. A market, a token or a log the page never loaded
  from the indexer in this session has nothing kept and behaves as below.
- **The rest is from what was seen.** The depth chart, and the last price, 24 h figures, chart and activity log of a market with nothing kept,
  are built from the book and the fills seen since standalone mode started (a fill counts once your node shows its transaction): earlier
  trades are not included, so "24 h" means "since the switch" when that is shorter.
- **Your tokens stay sellable.** The token holdings the indexer listed for your wallet are kept too; each one is checked on your node before
  it is offered, so one you spent meanwhile is not.
- **Needs the indexer, so unavailable here:** pair markets, holders, the order history and fills under My orders, and notifications of your
  orders. A token the page never read from the
  indexer this session is not listed, and its page says it is not known in standalone mode (the Trade tab keeps leading to it); it opens again once
  the indexer is back. A token without a known declaration or program default for its decimals, and whose market scale the indexer did
  not give this page before the switch, cannot be traded in this mode (its scale cannot be checked without the indexer): the ticket says so.
- **Trading goes to the node as always**: you sign in your wallet and the page sends the transaction to the node.
- **Back to the indexer**: when the indexer answers again within 100 seconds of the chain (twice, five seconds apart, so one that flickers does not bring it back), the
  page switches back by itself and its book is used again (the indexer's book wins). What standalone mode collected is dropped; the kept indexer data is replaced by what the indexer says now.

Settings has three switches for it: **"Standalone mode (use the node only)"** keeps the page in standalone mode whatever the indexer does,
and then the page sends the indexer no request for the market (the token-logo blocklist is still read from it); **"Fall back to standalone
mode automatically when the indexer is down"** (on by default); and **"Return to the indexer (book and charts) automatically when it is
back"** (on by default; off, the bell's current status says "The indexer answers again" with a button "Use the indexer again"). They apply at once and are
kept in this browser like the other settings.

## 10. Fees: what goes where

There is **no KOB fee**: no protocol fee, no operator key, no admin function in the order contracts, and the project's hosted app adds nothing
to your orders (`docs/ops/web-hosting.md`, neutrality rules). What you pay:

| Item | What it is | Where it goes | Returned? |
|---|---|---|---|
| **Network fee** | The Kaspa transaction fee of the transaction you sign (placing, cancelling, merging ...), shown in the confirmation. | The network (miners). | No. |
| **Carrier KAS** | KAS held in each contract output (default 1 KAS per UTXO; "Carrier KAS is not a fee"). | Locked in the order or token UTXO. | Yes, when the order ends or the tokens are spent or merged. |
| **Delivery carrier** | A buy deposits one per possible fill; it rides on the tokens delivered to you. | Unused ones return with a cancel or refund, or buy more tokens (section 6). A used one stays on your token UTXO until you merge or sell. | Yes (see "KAS on your token UTXOs"). |
| **Priority tip** (optional, default 0) | Your tip per token to make matchers prefer your order (the chain has no time priority). A sell receives price minus tip, a buy pays price plus tip. It is part of the all-in price shown. | The matcher that fills the order. | No. |
| **Refund tip** | Kept in the order. | Paid only to whoever refunds the expired order; otherwise returned to you. | Yes, unless someone refunds it. |
| **Keeper tip** (stops, trailing) | Prepaid for the matcher that arms or trails your stop. | The keeper, per update. | The confirmation shows how much is reserved. |
| **The spread** | When your limit crosses the market it fills as a taker at your limit; "the matcher keeps the difference" to the better price. | The matcher. | No. |

Matchers pay the network fee of the fill transaction themselves; they earn the spread and the tips. Two switches in Settings
change what your own transactions pay: "Pay the priority fee" (also counts the storage mass, KIP-9; by default a transaction pays
exactly the node's relay minimum) and "Dynamic network fee" (pay the rate the node currently estimates, capped, instead of the
minimum). Neither is the "Priority tip" of the ticket, which goes to the matcher. When the node's fee estimate shows contended blocks
(the normal rate at least 10 percent above the relay minimum), the order's final confirmation adds a note (KOB transactions are ranked by their storage mass, which the normal fee does not cover, so this one
may wait; the priority fee is in Settings); it only informs, it never changes a fee or a setting, and it is not shown when that switch is on.
The command-line tool has the first switch as `--priority-fee` (its notice under contention names the flag).

## 11. Private-key guidance

Use an extension wallet when you can. The private key entry exists for places where there is none.

* Press **Connect** in the header: with no extension it opens the entry (on a desktop with an extension, **Settings > Private key > Use a private
  key** does). The key is typed into a separate, sandboxed frame ("Private key signer") that the page's own
  code cannot read. It shows each transaction, decoded from the transaction itself, and signs only after you press **Approve**.
* The frame asks for a **64-character hexadecimal key (0-9, a-f)**. A seed phrase of 12 or 24 words does **not** work.
* **The key stays in this tab's memory only** (the form says so in one line: "Testnet and small amounts only"). Reloading or closing the page forgets it and you
  enter it again. If your phone discards the background tab while you copy the key from another app, the session (and any ladder or
  cancel-all in progress) is lost.
* Use a **dedicated key with a small balance**, not your main wallet.
* **Approve** stays locked until you have seen the whole request: "Keep this window fully on screen and scroll through every line.
  Anything over it, a zoomed page or a cut-off window keeps it locked."
* **Token amounts.** The KAS lines, the fee, the keys that receive funds and an order's KAS total are exact. A token amount is
  turned into whole tokens with decimals the frame is told. Only a label that says "from the pinned token table" is the frame's
  own. Any other unit comes from the app, so a changed app page can show 1 token where 10 or 1,000,000 move. Check the KAS lines
  and the fee, and send a small amount first when the label does not say "from the pinned token table".
* **Inputs you do not sign.** A transaction can spend UTXOs your key does not sign, such as an order you take or a custody. Your
  signature binds only where such a UTXO is (its outpoint), not what it holds, and the frame reads no node. So for every such input
  the app gives the frame the **previous transaction** that created it, and the frame signs nothing without it. The frame computes
  that transaction's id itself (kob-wasm `prevOutput`, the hashing consensus names transactions with) and requires it to be the id
  the outpoint names. The output there then fixes the UTXO's KAS, script and covenant id, and a claim of the app that differs
  refuses the request. A previous transaction does not fix the DAA score of the UTXO, nor which entry of its script the app spends
  it through, nor whether it is still unspent. The frame says under the fee that every input you do not sign was checked this way.
* **Where the previous transactions come from.** The app takes them, in this order, from:
  * what this browser holds: the transactions the key signed here, and those the app had before. The ones you need to withdraw
    your own funds are kept in this browser's storage (`kob.prev-txs.v1:<network>`): those the key signed after you approved,
    and those that created an output of your own orders and holdings. Another key's transaction, such as the order a take
    spends, is held by the open page only, so nobody else's activity can push yours out. The store keeps at most 256
    transactions, about 1 MB, and none above 32,000 characters. When it is full, the ones the key signed stay longest, and the
    oldest go first. An entry goes once the node accepted a transaction that spends the outputs it was kept for, or the index
    reports them spent. Signing alone does not drop it, so a cancel the node refused can be tried again after a reload. So a
    cancel right after the place, the next step of a chain, or a cancel of an order placed here before a reload needs nothing
    more. The store holds public transactions only, never the key. Anyone who can read this browser's storage learns which
    orders and coins it acts on. Each one is checked by its id again when it is used.
  * the index (`GET /v1/txs`, one request for up to 64 transactions, asked again at most twice for the ones it defers).
  * in standalone mode, the KOB transactions of the blocks the app read from the node since the mode started: those that place,
    continue or end an order. Those of your own orders are kept apart from everyone else's, so other traffic cannot push them
    out. Among them, the one that created the current output of each of your live orders is kept while the order is live.
    This adds no node request and no data on the wire: they are the block notifications the mode reads anyway.

  It asks no other service for them. The index learns a transaction a few seconds after the network accepts it, and it keeps none
  created before it started keeping them. When one cannot be had, the app says why before the frame opens, and nothing is signed:
  the index does not have it yet (try again in a minute), has it but answered too much at once to return it in time (try again),
  keeps no copy, cannot be reached, answered another transaction, or reports the coin already spent (refresh and plan again).
  You can also do the action with the same key in an extension wallet (KasWare or Kaspire) on a desktop, or with the `kob`
  command line. Neither needs previous transactions. Your secret key must then be in that program too, so put it only into
  software you trust. An extension wallet does not check the coins it does not sign against the transactions that created them;
  it signs what the app built after the app's own checks. A phone's browser has no extension wallets, so there the action waits
  for the index, or is done on a desktop.
  In standalone mode an output made before the mode started, for example an order of yours that someone else filled while the index
  was down, has no previous transaction here unless this browser signed it.
* This does not protect against a malicious script that already runs in the page: such a script could draw a fake key field. Only
  open the app from an address you trust, and prefer an extension wallet.
* Every hour a GitHub workflow compares every file the site serves with the build that was deployed, and raises an alarm on a
  difference (`docs/ops/web-hosting.md` 7a). It finds a change after the fact, within about an hour, not before your visit.

Never type a key anywhere else, never paste it in chats, and do not keep it in a screenshot.

### Check the site yourself

You can check that a file your browser got is one that KOB's GitHub build made. You need no GitHub account.

1. **Download the file and hash it outside the browser.** This is the dependable way. Ask for it the way a browser does
   (`Accept: text/html`), because a host can change only the pages it sends to browsers. For the signer page:
   * Windows (PowerShell):
     ```
     curl.exe -sL -H "Accept: text/html" -o signer.html https://kob.kaspa.ag/signer.html
     (Get-FileHash signer.html -Algorithm SHA256).Hash.ToLower()
     ```
     `certutil -hashfile signer.html SHA256` prints the same. Use `curl.exe`: PowerShell's own `Invoke-WebRequest` stops at the
     page's redirect.
   * macOS or Linux:
     ```
     curl -sL -H "Accept: text/html" -o signer.html https://kob.kaspa.ag/signer.html
     shasum -a 256 signer.html        # Linux: sha256sum signer.html
     ```
   For another file, put its path in place of `signer.html`, for example `assets/main-XXXXXXXX.js` with the name your browser
   loaded. The browser's Network tab lists every file a visit loads.
2. **Look the hash up.** Open `https://api.github.com/repos/RossKU/kob/attestations/sha256:` followed by the 64 characters. A list of
   attestations means a workflow of this repository built exactly these bytes. "Not Found" means no build of KOB made them. The full
   list of a deployment, with every file and its sha256, is in the summary of its deploy-pages run on GitHub (it may need a login).
3. **In the browser's developer tools** (F12), the Network tab shows the files the browser received. Firefox: right-click a request,
   *Save Response As*. Chrome: in the Sources tab, right-click the file, *Save as*. Hash the saved file as in step 1. Do not hash it
   with code typed into the Console: that code runs inside the page, and a changed page can fake `fetch` or the hash function.
4. **The hash in a file name** (the `XXXXXXXX` of `main-XXXXXXXX.js`) is computed when the app is built. Nothing checks it when the
   file loads, so a host can serve other bytes under the same name. It only tells which build a page asks for.

A match proves that these files, on this visit, are bytes a KOB build made. It does not say they are the newest build, nor that a
later visit gets the same. It does not cover the index's data, the node, or a wallet extension.

## 12. Create a token, and find one you created earlier

**Create token** (header) makes a fixed-supply token: name, ticker, decimals, supply, and the holders. It takes two transactions
and one approval: the first records its details on chain, the second creates the token. The supply is fixed forever; there is no mint
and no burn. Each token output of the creation locks some KAS (the carrier, default 10 KAS: a creation puts many token outputs in one transaction, which a smaller carrier would not fit; order carriers are smaller, 1 KAS by default), returned when the tokens are spent or merged. The
summary shows "KAS locked in token outputs" and the network fees. Anyone may pick any ticker; the form warns when it equals or looks like a ticker in the page's
registry (on a testnet-10 page the registry holds no tokens, so there is no warning there, and it never sees tokens the registry
does not list). The covenant id tells tokens apart. Decimals may be 0 to 18, but the market uses at most 9: a token with more
trades with 9 decimals, so choose 9 or fewer.

The token runs on the **published KCC-20 reference app** by default (the program other tools, such as kascov.io, list as a KCC-20 token);
it creates only token holders, no minter, so nobody can mint more. Under **Advanced > Token program** you can choose **Standalone 3 / 3**
instead: a transfer of that token costs less, but other indexers (kascov.io) do not recognise it as a KCC-20 token. Measured on testnet-10
on 2026-11-04: creating a token costs 0.00415 KAS either way; sending it (one holder to one) costs about 0.0090 KAS with the default and
0.0068 KAS with the standalone program. Tokens created earlier on the standalone program stay fully tradable. The program is fixed when the
token is created.

KOB has no "everyone mints" feature: a creation here makes the whole supply at once and never sets up a public minter or a seed. A token
whose program has a public mint is minted on other services; it trades on KOB like any token of an allowlisted program (the published KCC-20 app
is one), and what is left to mint shows as "Mint left" in its token details ("Status and checks").

**After creation: keep, sell at one price, or sell on a curve.** The **After creation** section offers "Keep all in my wallet"
(nobody can buy until you place a sell order), "Sell at one price" (one sell order at a fixed price, placed right after the token
exists) and "Sell on a curve" (one sell order whose price steps up as it sells, created with the token). For both sales, "For sale"
sets the tokens offered and "Keep in my wallet" the rest. A curve has **Levels**, **Total if sold out** and a **Shape**:

* **Linear**: you choose the levels and the **Last level** as a multiple of the first price.
* **Chromatic**: each level is one semitone (2^(1/12), about +5.95 %) above the one before, as Kaspa's emission falls one semitone a
  month; every 12 levels double the price. You choose **Octaves**; the top level is 2^octaves times the first.

The form draws "Price by share sold" and shows the first, last and average price. A curve has no expiry, and you can cancel it any time.

**Creator lock.** "Lock my share until" (No lock, 30, 90, 180 or 365 days, or a date within 10 years) locks the share you keep on
chain (with a sale, the part you keep, not the part for sale). Nobody can move it before the date, not even you. Buyers see the lock on
the token page. By default the lock **opens automatically** ("until {date}, opens automatically"): the creation also sends 1 KAS to the
lock (the "Lock coin"). After the date anyone may send the release, and it can pay only you: the tokens and that KAS, less a small fee
and a tip. Executors release open locks for a 0.01 KAS tip; you can also press **Release now** in Portfolio (no signature needed).
To sign the unlock yourself instead, turn on **Manual unlock** in Settings, Creator lock, before you create the token. Such a lock opens
only with your own signature after the date: Portfolio offers **Unlock** (your wallet must sign script inputs; otherwise the CLI and your
private key). A lock already created keeps its kind.

After creation the page shows the token id and "Open its market". The token appears in the Market list once a first sell order exists;
until then only a wallet that holds it can open it. KOB keeps no listing. The "registry entry" the page offers is optional: apps read
the on-chain record.

**Your tokens are found from your key.** A token created with the current version is listed for your key in any browser. A token
created by an **older** version was known only to the browser that created it. To find such a token again:

1. Open **Settings** (footer: "Settings and data"), section **Find a token you created earlier**.
2. Enter the **Token (covenant id)** and the **Amount your key received at creation** (in whole tokens, as the create form showed it,
   for example 1000). If the token declares no decimals on chain, also enter the **Decimals of the token**.
3. Press **Find it**. The app asks the node whether your key holds an output of that token with exactly that amount; it
   remembers it ("Found N output(s) of this token for your key"). If it says none, check the amount (exactly what the creation
   gave your key) and that this is the wallet that created it.

The **Token tracker** panel of Settings lists the tracked outputs and can export or import them as a backup.

## 13. Backups and local data

The terms of an order exist only in its placement transaction. This browser keeps a **record** of each order so you can cancel it
without the indexer. Under **My orders** > "Recover and back up" press **Export backup** and keep the file. "Import file" takes a
KOB backup or a maker recovery file; every record is re-checked and only orders your key placed are added. "Rescan from my records"
reads them again. If the browser cannot store the records the page warns "Your order records are not saved" and keeps them in the
tab only: export a backup now.

**Settings** also holds the node, indexer and registry URLs, the **Display currency** (KAS, or approximate US dollars for the values you read: the market list's price, volume, market cap and depth, a market's last price and 24 h figures, the Portfolio's summary and balances value; kept in this browser as `kob.currency`; the order book, the ticket, the order and fill tables and the Activity feed always stay in KAS, a price you type or sign is never converted; the dollars use the KAS price your indexer fetches, say where it came from and how old it is, are an estimate and not a quote, show KAS instead when the price is missing or older than 10 minutes, and on testnet use the mainnet price for display only), the switches for token icons and for logos from creator sites (kept in this browser as `kob.icons` and `kob.icons.creator`), "Local data" (what this browser stores) and "Clear local data". Export a
backup first: orders on chain stay, but without their records the app can only find them through the indexer.

## 14. Words you will meet

| Word | Meaning |
|---|---|
| Covenant id | The 64-hex identity of a token (or of an order). The ticker is not an identity. |
| UTXO | An unspent output: a coin of KAS or a token. A wallet's balance is made of many. |
| Carrier | The KAS that sits in a contract output. Not a fee; returned when the output is spent. |
| Escrow | What an order holds: tokens for a sell, a KAS budget for a buy. |
| Matcher / keeper | Programs run by third parties that fill crossing orders (matcher) and refund expired ones or arm stops (keeper). Anyone may run one. |
| Indexer | The server that follows the chain and lists books, trades and orders. |
| Tip | An optional payment to the matcher, set by you in the ticket. |
| DAA score | Kaspa's block-time counter (10 per second). The app turns it into times such as "in 90 d". |
| Stray | A token output sent to an order from outside. Sweep or cancel to recover it. |
| sompi | The smallest unit of KAS (1 KAS = 100,000,000 sompi). |
| Tick / price step | The smallest price change of a market. |
