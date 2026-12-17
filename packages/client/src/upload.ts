import { RspcTransportError } from "./error";
import { decodeEnvelope } from "./protocol";
import type { FileRoute, RequestCredentialsMode } from "./types";

/** A separate HTTP operation. Never a JSON Procedure or a refresh target. */
export type UploadOperation = {
  kind: "upload";
  input: unknown;
  output: unknown;
  error: unknown;
};

export interface UploadOptions {
  headers?: Record<string, string>;
  credentials?: RequestCredentialsMode;
  signal?: AbortSignal;
}

/** One multipart POST. Fetch supplies the boundary and must not replay redirects. */
export function createUpload<P extends UploadOperation>(
  route: string | FileRoute<P>,
  { baseUrl = "" }: { baseUrl?: string } = {},
) {
  const url = typeof route === "string" ? route : baseUrl.replace(/\/$/, "") + route.path;
  return async (
    meta: P["input"],
    file: Blob,
    { headers, credentials, signal }: UploadOptions = {},
  ): Promise<P["output"]> => {
    signal?.throwIfAborted();
    const requestHeaders = new Headers(headers);
    requestHeaders.delete("content-type");
    requestHeaders.set("x-rspc-upload", "1");
    const body = new FormData();
    const json = JSON.stringify(meta);
    if (json === undefined) throw new TypeError("Expected JSON upload metadata");
    body.append("meta", json);
    // The filename overload requires an actual Blob and prevents string coercion.
    body.append("file", file, "upload");

    let response: Response;
    try {
      response = await fetch(url, {
        method: "POST",
        body,
        headers: requestHeaders,
        credentials,
        signal,
        redirect: "error",
      });
    } catch (cause) {
      signal?.throwIfAborted();
      throw new RspcTransportError("upload request failed", { cause });
    }
    const { status } = response;
    const type = response.headers.get("content-type")?.split(";", 1)[0];
    if (type?.trim().toLowerCase() !== "application/json") {
      void response.body?.cancel().catch(() => {});
      throw new RspcTransportError("expected JSON upload response", { status });
    }
    let parsed: unknown;
    try {
      parsed = await response.json();
    } catch (cause) {
      signal?.throwIfAborted();
      throw new RspcTransportError("invalid upload response", {
        cause,
        status,
      });
    }
    signal?.throwIfAborted();
    const envelope = decodeEnvelope(parsed, status, false);
    if (envelope instanceof Error) throw envelope;
    if (status !== 200) {
      throw new RspcTransportError("unexpected upload status", { status });
    }
    return envelope.data as P["output"];
  };
}
