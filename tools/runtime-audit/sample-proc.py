#!/usr/bin/env python3
"""Read-only per-thread CPU, run-queue wait, context switch and RSS deltas; no ptrace."""
import argparse
import os
from pathlib import Path
import time


def sample(pid):
    proc = Path('/proc') / str(pid)
    threads = {}
    for task in (proc / 'task').iterdir():
        try:
            stat = (task / 'stat').read_text()
            # comm can contain spaces and parentheses; field 3 starts after its last ')'.
            name = stat[stat.index('(') + 1:stat.rindex(')')]
            fields = stat[stat.rindex(')') + 1:].split()
            cpu = (int(fields[11]) + int(fields[12])) / os.sysconf('SC_CLK_TCK')
            values = dict(line.split(':', 1) for line in (task / 'status').read_text().splitlines() if ':' in line)
            try:
                runtime, wait, slices = map(int, (task / 'schedstat').read_text().split()[:3])
            except (OSError, ValueError):
                runtime = wait = slices = None
            threads[int(task.name)] = (name, cpu, runtime, wait, slices,
                                       int(values['voluntary_ctxt_switches']),
                                       int(values['nonvoluntary_ctxt_switches']))
        except (FileNotFoundError, ProcessLookupError):
            continue  # thread exited while sampling
    rss = next((line.split(':', 1)[1].strip() for line in (proc / 'status').read_text().splitlines() if line.startswith('VmRSS:')), '?')
    return threads, rss


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('pid', type=int, help='explicit running pico-connect-linux or pico-connect-gui PID')
    parser.add_argument('--seconds', type=float, default=20)
    args = parser.parse_args()
    if not 0 < args.seconds <= 120:
        parser.error('seconds must be between 0 and 120')
    start = time.monotonic()
    old, rss0 = sample(args.pid)
    time.sleep(args.seconds)
    new, rss1 = sample(args.pid)
    elapsed = time.monotonic() - start
    print(f'pid={args.pid}, elapsed_s={elapsed:.3f}, RSS {rss0} -> {rss1}; '
          f'{len(old.keys()-new.keys())} exited, {len(new.keys()-old.keys())} new threads')
    print(f'{"tid":>8} {"comm":24} {"CPU%":>8} {"vol/s":>8} {"invol/s":>8} {"runq_ms/s":>12} {"slices/s":>10}')
    for tid in sorted(old.keys() & new.keys(), key=lambda t: new[t][1]-old[t][1], reverse=True):
        a, b = old[tid], new[tid]
        wait = f'{(b[3]-a[3])/1e6/elapsed:12.2f}' if a[3] is not None and b[3] is not None else f'{"n/a":>12}'
        slices = f'{(b[4]-a[4])/elapsed:10.1f}' if a[4] is not None and b[4] is not None else f'{"n/a":>10}'
        print(f'{tid:8d} {b[0][:24]:24} {(b[1]-a[1])*100/elapsed:8.2f} '
              f'{(b[5]-a[5])/elapsed:8.1f} {(b[6]-a[6])/elapsed:8.1f} {wait} {slices}')


if __name__ == '__main__':
    main()
