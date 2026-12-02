// The gate of a poll loop that reads the indexer: its ticks are skipped while the indexer's reads
// fail (data/poll-backoff.ts).
import { useRef } from 'preact/hooks';
import { PollBackoff, readTrouble } from '../../data/poll-backoff';

/** What `usePollGate` needs of the services. */
export interface PollGateServices {
  config?: { indexerUrl: string };
  failover?: { state: { label: string } } | null;
  standalone?: { state: { active: boolean } } | null;
}

/**
 * Call the gate at each tick of a loop that polls every `normalMs`, and read only when it says
 * true. The indexer it asks about is the active one. In standalone mode the views read memory, so
 * it always says true.
 */
export function usePollGate(s: PollGateServices, normalMs: number): () => boolean {
  const backoff = useRef<PollBackoff | null>(null);
  backoff.current ??= new PollBackoff();
  const sRef = useRef(s);
  sRef.current = s;
  const msRef = useRef(normalMs);
  msRef.current = normalMs;
  const gate = useRef(() => {
    const cur = sRef.current;
    const base = cur.failover?.state.label ?? cur.config?.indexerUrl ?? '';
    if (!base || cur.standalone?.state.active) return true;
    return backoff.current!.due(readTrouble(base), msRef.current, Date.now());
  });
  return gate.current;
}
