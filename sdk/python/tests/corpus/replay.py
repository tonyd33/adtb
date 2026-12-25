"""
Replay each trace of the conformance corpus through the client and the code generated from the
trace's descriptors, each against a server of its own over a copy of its setup, and write
`observed-python.json` beside it. The code is left in `generated-python` under the traces.
"""

import argparse
import json
import os
import shutil
import subprocess
import sys
import time
from collections import Counter
from collections.abc import Iterator
from concurrent.futures import FIRST_COMPLETED, Future, ThreadPoolExecutor, wait
from dataclasses import dataclass, field
from pathlib import Path

from ..served import Home
from .conns import Conns
from .generated import bundles_of
from .render import Json
from .trace import VERSION, Op, Trace, read_trace

TRACE = "trace.json"
OBSERVED = "observed-python.json"
GENERATED = "generated-python"

LOOK = 0.25
"""How long to wait before looking again for traces put in place, in seconds."""


@dataclass(frozen=True)
class Options:
    traces: Path
    adtb: Path
    until: Path | None
    jobs: int
    reply_ms: int
    slow_ms: int


@dataclass
class Replayed:
    """What the replay of one trace counted and met."""

    done: int = 0
    ops: int = 0
    calls: int = 0
    files: int = 0
    messages: set[str] = field(default_factory=set)
    longest: float = 0
    """The seconds the longest operation took that its trace does not say may be slow."""
    slow: list[str] = field(default_factory=list)
    problems: list[str] = field(default_factory=list)


def _placed(directory: Path) -> Iterator[Path]:
    """Returns each trace's directory under `directory`. A name with a dot first holds none."""
    for entry in sorted(directory.iterdir()):
        if not entry.is_dir() or entry.name.startswith(".") or entry.name == GENERATED:
            continue
        if (entry / TRACE).exists():
            yield entry
        else:
            yield from _placed(entry)


def _timed(trace: Trace, op: Op, took: float, slow_ms: int, out: Replayed) -> None:
    """Note that `op` took `took` seconds, a problem when that is long and `trace` says no why."""
    why = trace.slow.get(str(op.line))
    if why is None:
        out.longest = max(out.longest, took)
    if took * 1000 <= slow_ms:
        return
    what = f"{trace.case}: the {op.kind} at line {op.line} took {took:.1f} s: "
    out.slow.append(what + (why or "replay-slow.txt does not list it"))
    if why is None:
        out.problems.append(out.slow[-1])


def _made(conns: Conns, trace: Trace, slow_ms: int, out: Replayed) -> dict[str, Json]:
    """Make the operations of `trace`. Returns the observed file."""
    observed: list[Json] = []
    try:
        for op in trace.ops:
            out.ops += 1
            asked = time.monotonic()
            try:
                made = conns.made(op)
            except Exception as e:
                why = f"the {op.kind} at line {op.line} has no outcome: {e}"
                raise RuntimeError(why) from e
            finally:
                _timed(trace, op, time.monotonic() - asked, slow_ms, out)
            if op.observed:
                observed.append({"line": op.line, "op": op.kind, **made})
        conns.left()
    finally:
        conns.closed()
    out.calls = conns.calls
    out.messages = conns.sent
    messages: list[Json] = [*sorted(conns.sent)]
    return {
        "format": "adtb-observed",
        "version": VERSION,
        "lang": "python",
        "ops": observed,
        "messages": messages,
    }


def _replay(home: Home, at: Path, name: str, options: Options) -> Replayed:
    """Replay the trace at `at` in a directory `name`, leaving no observed file when it fails."""
    out = Replayed()
    copy = home.path / name
    try:
        (at / OBSERVED).unlink(missing_ok=True)
        trace = read_trace(at / TRACE)
        bundles = bundles_of(at, name, options.traces / GENERATED)
        out.files = len(bundles)
        subprocess.run(
            ["cp", "--recursive", "--sparse=auto", "--no-target-directory", at / "setup", copy],
            check=True,
            capture_output=True,
        )
        args = [str(copy / trace.database), "--only-asked", "--unix", str(copy / "serve.sock")]
        args += [each for file in trace.deploy for each in ("--bundle", str(at / file))]
        args += [each for setting in trace.settings for each in ("--option", setting)]
        patience = options.reply_ms / 1000
        with home.serving(str(options.adtb), *args, directory=copy, patience=240) as unix:
            conns = Conns(Path(unix), trace, bundles, patience)
            observed = _made(conns, trace, options.slow_ms, out)
        (at / OBSERVED).write_text(json.dumps(observed), encoding="utf-8")
        out.done = 1
    except Exception as e:
        out.problems.append(f"{at}: {e}")
    finally:
        shutil.rmtree(copy, ignore_errors=True)
    return out


def _taken(running: set[Future[Replayed]]) -> list[Replayed]:
    """Wait up to `LOOK` seconds for one of `running` to end. Take out and return those that did."""
    # A signal that comes as the main thread starts to wait runs its handler once the wait ends.
    done = wait(running, LOOK, FIRST_COMPLETED).done
    running -= done
    return [each.result() for each in done]


def _all(home: Home, options: Options) -> list[Replayed]:
    """Replay every trace, `options.jobs` at once."""
    seen: set[Path] = set()
    running: set[Future[Replayed]] = set()
    ended: list[Replayed] = []
    with ThreadPoolExecutor(options.jobs) as pool:
        try:
            while True:
                # Read before the look below, which then sees every trace put in place before it.
                last = options.until is None or options.until.exists()
                for at in _placed(options.traces):
                    if at in seen:
                        continue
                    seen.add(at)
                    running.add(pool.submit(_replay, home, at, str(len(seen)), options))
                    while len(running) >= options.jobs:
                        ended += _taken(running)
                if last:
                    while running:
                        ended += _taken(running)
                    return ended
                time.sleep(LOOK)
        except BaseException:
            pool.shutdown(wait=False, cancel_futures=True)
            home.stop()
            raise


def _count(text: str) -> int:
    if not text.isascii() or not text.isdigit() or int(text) < 1:
        raise argparse.ArgumentTypeError("no positive integer")
    return int(text)


def main() -> int:
    parser = argparse.ArgumentParser(prog="python3 -m tests.corpus.replay", description=__doc__)
    parser.add_argument("--traces", type=Path, required=True, help="the directory of the traces")
    parser.add_argument("--adtb", type=Path, required=True, help="an adtb of the testing feature")
    until = "take each trace as it is put in place, until this file exists"
    parser.add_argument("--until", type=Path, help=until)
    jobs = os.process_cpu_count() or 1
    parser.add_argument("--jobs", type=_count, default=jobs, help="the traces replayed at once")
    patience = "how long a client waits for the server's next byte"
    parser.add_argument("--reply-ms", type=_count, default=240_000, help=patience)
    slow = "how long an operation takes whose trace does not say why it may take longer"
    parser.add_argument("--slow-ms", type=_count, default=60_000, help=slow)
    given = parser.parse_args()
    options = Options(
        traces=given.traces.resolve(),
        adtb=given.adtb.resolve(),
        until=given.until,
        jobs=given.jobs,
        reply_ms=given.reply_ms,
        slow_ms=given.slow_ms,
    )
    shutil.rmtree(options.traces / GENERATED, ignore_errors=True)
    (options.traces / GENERATED).mkdir()
    with Home() as home:
        ended = _all(home, options)
    messages = Counter(message for each in ended for message in each.messages)
    problems = [problem for each in ended for problem in each.problems]
    if not ended:
        problems.append(f"{options.traces} holds no trace")
    if home.started != home.reaped:
        problems.append("a server started is not reaped")
    says = "replay python: "
    print(
        f"{says}{sum(e.done for e in ended)} traces, {sum(e.ops for e in ended)} operations, "
        f"the longest not listed {max((e.longest for e in ended), default=0) * 1000:.0f} ms, "
        f"{home.started} servers started, {home.reaped} reaped, {options.jobs} at once, "
        f"{sum(e.files for e in ended)} files of code generated, "
        f"{sum(e.calls for e in ended)} calls made by it"
    )
    print(f"{says}messages sent: {', '.join(f'{m} {n}' for m, n in sorted(messages.items()))}")
    for what in sorted(slow for each in ended for slow in each.slow):
        print(f"{says}slow: {what}")
    for problem in sorted(problems):
        print(problem)
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
