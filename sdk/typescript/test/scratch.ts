import { existsSync, mkdtempSync, readdirSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const PREFIX = "adtb-ts-";

/**
 * Make a directory in the system's temporary directory, short enough for a socket's path and named
 * for this process, removing first each one whose process was killed before it removed its own.
 */
export function scratch(): string {
  for (const name of readdirSync(tmpdir())) {
    const pid = new RegExp(`^${PREFIX}([0-9]+)-`).exec(name)?.[1];
    if (pid !== undefined && !existsSync(`/proc/${pid}`)) removed(join(tmpdir(), name));
  }
  return mkdtempSync(join(tmpdir(), `${PREFIX}${process.pid}-`));
}

export function removed(directory: string): void {
  rmSync(directory, { recursive: true, force: true });
}
