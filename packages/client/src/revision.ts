export { tagsHit } from "./protocol";

const EPOCH_RE = /^[A-Za-z0-9_-]+$/;
const SEQ_RE = /^\d+$/;

export interface ParsedRevision {
  readonly epoch: string;
  readonly seq: number;
}

/**
 * Parse a scoped causal revision token `"<epoch>:<seq>"`.
 *
 * Matches Rust `Revision::parse`: `epoch` matches `[A-Za-z0-9_-]+` and `seq` is a non-negative
 * safe integer (`0..=Number.MAX_SAFE_INTEGER`).
 */
export function parseRevision(rev: string | undefined): ParsedRevision | undefined {
  if (typeof rev !== "string") return undefined;
  const sep = rev.indexOf(":");
  if (sep <= 0 || sep === rev.length - 1) return undefined;
  const epoch = rev.slice(0, sep);
  if (!EPOCH_RE.test(epoch)) return undefined;
  const seqRaw = rev.slice(sep + 1);
  if (!SEQ_RE.test(seqRaw)) return undefined;
  const seq = Number(seqRaw);
  return Number.isSafeInteger(seq) && seq >= 0 ? { epoch, seq } : undefined;
}
