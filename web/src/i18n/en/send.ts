// The send flow of an order action and its one-line status (ui/confirm/send.ts, SendStatus.tsx).
// Keys are `send.*`. Decoder findings are in `issues.*`.
export default {
  'send.checking': 'Checking the order...',
  'send.confirming': 'Confirm the order...',
  'send.continueInWallet': 'Continue in wallet',
  'send.cancelled': 'Cancelled. Nothing was sent.',
  'send.signing': 'Confirm in {wallet}...',
  // The visibility gate (wallet/visibility.ts). The coin this transaction spends is the change of
  // the one just sent, and the wallet has not seen it yet.
  'send.waitWallet': 'Waiting until {wallet} sees your last transaction...',
  'send.yourWallet': 'your wallet',
  'send.confirmTitle': 'Confirm order',
  'send.via': 'via {wallet}',
  'send.sending': 'Sending...',
  'send.submitted.waiting': 'Submitted, waiting for a block:',
  'send.submitted.confirmed': 'Accepted by the network:',
  'send.submitted.unconfirmed': 'Submitted, not seen in a block yet; check again in a minute:',
  'send.noWallet': 'Connect your wallet to sign.',
  'send.accountChanged': 'The wallet account changed (planned for {planned}, now {now}). Nothing was sent; try again.',
  'send.networkMismatch': 'Wallet on {wallet}, app on {app}: switch the wallet network and try again.',
  'send.alreadySpending': 'Your last transaction already spends a coin of this one (it is on its way to a block). Nothing was sent; wait a few seconds and try again.',
  'send.signerUnsignedInput': 'The private key signer does not sign this: it spends a UTXO without your signature that it cannot tie to an order you sign, such as a stray token UTXO sent to your order. Nothing was sent. Use a wallet extension (KasWare or Kaspire) for this action.',
  'send.signerKronPresence': 'The private key signer does not sign this: it spends a KRON token UTXO it cannot tell from your own KRON tokens, next to a KAS coin of your key. Nothing was sent. Use a wallet extension (KasWare or Kaspire) for this action.',
  // Only order and token coins are read on the node; the wallet's own KAS coins are not.
  'send.inputsUnavailable': 'The node could not confirm the order or token coins this spends. Nothing was sent; try again.',
  'send.decodeFailed': 'The transaction could not be read back. Nothing was sent.',
  'send.checkFailed': 'The order could not be checked. Nothing was sent; try again.',
  // The heading of the red toast of a click that ended without its order (notify/failure-toast.ts),
  // shown as "<heading>: <reason>".
  'send.failed.order': 'Order not sent',
  'send.failed.take': 'Fill from the book stopped',
  'send.failed.merge': 'Merge stopped',
};
