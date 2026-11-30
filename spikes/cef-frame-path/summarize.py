#!/usr/bin/python3 -I
"""Prints one row per scenario from a results.jsonl written by session.sh."""
import json, sys
rows = [json.loads(l.split(' ', 1)[1].replace('NaN', 'null')) for l in open(sys.argv[1]) if l.startswith('SPIKE_RESULT')]
def f(v, d=1):
    return '-' if v is None else f'{v:.{d}f}'
print('label | paint fps | paint int p50/p99/max ms | late | cb us p50/p95/p99/max | gpu copy us p50/p95 | fence us p50 | import us p50 | src-signaled% | present fps | present int p50/p95/max | commit->present p50 | refresh ms | pool-exh | MPx copied | cpu% | gpu busy% | rAF')
for r in rows:
    pi, cb, g, fw, im, pr, lat = (r[k] for k in ('paint_interval_ms', 'callback_us', 'gpu_copy_us', 'fence_wait_us', 'import_us', 'present_interval_ms', 'commit_to_present_ms'))
    cpu = ' '.join(f'{k}={v}' for k, v in sorted(r['cpu_pct'].items()) if v >= 0.5)
    raf = r['console_last'].replace('SPIKE_RAF ', '')
    print(f"{r['label']} | {f(r['paint_fps'])} | {f(pi['p50'])}/{f(pi['p99'])}/{f(pi['max'])} | {r['late_paint_intervals']} | {f(cb['p50'],0)}/{f(cb['p95'],0)}/{f(cb['p99'],0)}/{f(cb['max'],0)} | {f(g['p50'],0)}/{f(g['p95'],0)} | {f(fw['p50'],0)} | {f(im['p50'],0)} | {f(r['src_fence_signaled_pct'],0)} | {f(r['present_fps'])} | {f(pr['p50'])}/{f(pr['p95'])}/{f(pr['max'])} | {f(lat['p50'])} | {r['refresh_ms']} | {r['pool_exhausted']} | {f(r['mean_copied_mpx'],2)} | {cpu} | {f(r['gpu_busy_pct'])} | {raf}")
