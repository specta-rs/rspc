// Re-export lightweight revision utilities and SSE feed helpers for internal test compatibility.
export { type ParsedRevision, parseRevision, tagsHit } from "./revision";
export { connectChangeFeed } from "./sse";
