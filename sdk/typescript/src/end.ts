import { type Position, whole } from "./bytes.ts";

/** How a request ended. */
export interface End {
  /** The result elements the server sent. */
  readonly rows: bigint;
  /** The times the server ran the call. */
  readonly attempts: bigint;
  /** The commit position, of a request that committed. */
  readonly commit: Position | undefined;
  /** The position of the snapshot a call that only read was evaluated at. */
  readonly snapshot: Position | undefined;
  /** Whether the call took effect but not every row was sent. */
  readonly incomplete: boolean;
}

export function readEnd(body: Uint8Array): End {
  return whole(body, (r) => {
    const end = {
      rows: r.u64(),
      attempts: r.uvarint(),
      commit: r.option(() => r.position()),
      snapshot: r.option(() => r.position()),
    };
    const incomplete = r.options([1n]).get(1n);
    if (incomplete !== undefined) whole(incomplete, () => {});
    return { ...end, incomplete: incomplete !== undefined };
  });
}
