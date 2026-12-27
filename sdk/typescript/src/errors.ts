import type { End } from "./end.ts";
import type { Request } from "./request.ts";
import type { Fields, Value } from "./value.ts";

export abstract class AdtbError extends Error {
  /**
   * Whether a request carrying a number may have committed although no reply said so. Send that
   * request again unchanged to learn its outcome. A Begin, a Rollback and a call inside an
   * interactive transaction commit nothing, whatever this says.
   */
  abstract readonly unsettled: boolean;
}

/** The server's bytes break the protocol. The connection is closed. */
export class MalformedError extends AdtbError {
  override readonly name = "MalformedError";
  readonly unsettled = true;
}

/**
 * A request states a value that is not of its type, or options that exclude each other. It names
 * the parameter, field or option and holds nothing of the value, which may be a password.
 */
export class EncodeError extends AdtbError {
  override readonly name = "EncodeError";
  readonly unsettled = false;
}

/** Returns `e`, an EncodeError among them saying that it is about `where`. */
export function located(e: unknown, where: string): unknown {
  return e instanceof EncodeError ? new EncodeError(`${where}: ${e.message}`) : e;
}

/** Returns the code of the failure `e` of Node's, whose message can quote what the caller passed. */
export function codeOf(e: unknown): string {
  const code = typeof e === "object" && e !== null && "code" in e ? e.code : undefined;
  return typeof code === "string" ? code : "a failure without a code";
}

/** A descriptor is not one this client accepts. */
export class DescriptorError extends AdtbError {
  override readonly name = "DescriptorError";
  readonly unsettled = false;
}

export type ConnectReason =
  | "plaintext"
  | "options"
  | "unbindable"
  | "scram"
  | "edition"
  | "transport"
  | "timeout"
  | "closed";

/** No connection was made, for a reason other than the server's refusal. */
export class ConnectError extends AdtbError {
  override readonly name = "ConnectError";
  readonly unsettled = false;
  readonly reason: ConnectReason;

  constructor(reason: ConnectReason, message: string, options?: { cause: unknown }) {
    super(message, options);
    this.reason = reason;
  }
}

/** The server refused the handshake. */
export class RefusedError extends AdtbError {
  override readonly name = "RefusedError";
  readonly unsettled = false;
  readonly code: number;
  readonly reason: string;

  constructor(code: number, reason: string, message: string) {
    super(message === "" ? reason : `${reason}: ${message}`);
    this.code = code;
    this.reason = reason;
  }
}

/** The connection ended before the reply. */
export class ConnectionError extends AdtbError {
  override readonly name = "ConnectionError";
  readonly unsettled = true;
  readonly reason: "closed" | "timeout" | "transport";

  constructor(
    reason: "closed" | "timeout" | "transport",
    message: string,
    options?: { cause: unknown },
  ) {
    super(message, options);
    this.reason = reason;
  }
}

/** The connection had ended before any byte of the request was written. */
export class UnwrittenError extends AdtbError {
  override readonly name = "UnwrittenError";
  readonly unsettled = false;
}

/** What a caller does about an Error: the constructor of the prelude sum `Error`. */
export type ErrorClass = "Retry" | "Rejected" | "Fatal";

/** The server answered the request with Error. */
export class ServerError extends AdtbError {
  override readonly name = "ServerError";
  readonly class: ErrorClass;
  /** The name of the reason's constructor. */
  readonly reason: string;
  readonly fields: Fields;
  /** The encoding of the value of the prelude sum `Error`. */
  readonly value: Uint8Array;

  constructor(cls: ErrorClass, reason: string, fields: Fields, value: Uint8Array) {
    super(`${cls} { ${reason} }`);
    this.class = cls;
    this.reason = reason;
    this.fields = fields;
    this.value = value;
  }

  get isSerialization(): boolean {
    return this.class === "Retry" && this.reason === "Serialization";
  }

  /**
   * True for `Fatal { Storage }`, which leaves in doubt whether the request committed. The one other
   * failure that can answer a request that committed, `Rejected { RequestCommitted }`, says that it did.
   */
  get unsettled(): boolean {
    return this.class === "Fatal" && this.reason === "Storage";
  }
}

/** The call took effect, but its reply was cut off before all of its result was sent. */
export class IncompleteError extends AdtbError {
  override readonly name = "IncompleteError";
  readonly unsettled = false;
  /** The elements of the result that arrived. */
  readonly rows: readonly Value[];
  readonly end: End;

  constructor(rows: readonly Value[], end: End) {
    super(`the call took effect and ${rows.length} elements of its result arrived, not all`);
    this.rows = rows;
    this.end = end;
  }
}

/** A Commit whose outcome is unknown. Send `request` again: its reply says whether it committed. */
export class UnsettledError<T> extends AdtbError {
  override readonly name = "UnsettledError";
  readonly unsettled = true;
  readonly request: Request<T>;

  constructor(request: Request<T>, cause: AdtbError) {
    super(`the outcome of request ${request.number} is unknown: ${cause.message}`, { cause });
    this.request = request;
  }
}
