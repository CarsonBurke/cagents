#!/usr/bin/python3 -I
"""Prints one row per scenario from a results.jsonl written by session.sh."""
import json, sys
rows = [json.loads(l.split(' ', 1)[1].replace('NaN', 'null')) for l in open(sys.argv[1]) if l.startswith('SPIKE_RESULT')]
# Input-mode runs carry no frame statistics.
rows = [r for r in rows if 'paint_fps' in r]
def f(v, d=1):
    return '-' if v is None else f'{v:.{d}f}'
print('label | paint fps | paint int p50/p99/max ms | late | cb us p50/p95/p99/max | gpu copy us p50/p95 | fence us p50 | import us p50 | src-signaled% | present fps | present int p50/p95/max | commit->present p50 | refresh ms | pool-exh | MPx copied | cpu% | blit-node gpu busy% | rAF')
for r in rows:
    pi, cb, g, fw, im, pr, lat = (r[k] for k in ('paint_interval_ms', 'callback_us', 'gpu_copy_us', 'fence_wait_us', 'import_us', 'present_interval_ms', 'commit_to_present_ms'))
    cpu = ' '.join(f'{k}={v}' for k, v in sorted(r['cpu_pct'].items()) if v >= 0.5)
    raf = r['console_last'].splitlines()[0][:60].replace('SPIKE_RAF ', '') if r['console_last'] else ''
    print(f"{r['label']} | {f(r['paint_fps'])} | {f(pi['p50'])}/{f(pi['p99'])}/{f(pi['max'])} | {r['late_paint_intervals']} | {f(cb['p50'],0)}/{f(cb['p95'],0)}/{f(cb['p99'],0)}/{f(cb['max'],0)} | {f(g['p50'],0)}/{f(g['p95'],0)} | {f(fw['p50'],0)} | {f(im['p50'],0)} | {f(r['src_fence_signaled_pct'],0)} | {f(r['present_fps'])} | {f(pr['p50'])}/{f(pr['p95'])}/{f(pr['max'])} | {f(lat['p50'])} | {r['refresh_ms']} | {r['pool_exhausted']} | {f(r['mean_copied_mpx'],2)} | {cpu} | {f(r['gpu_busy_pct'])} | {raf}")
if any(r.get('gpus') for r in rows):
    print()
    print('label | ' + ' | '.join(f'{n} awake%/busy%' for n in sorted(next(r['gpus'] for r in rows if r.get('gpus')))))
    for r in rows:
        if r.get('gpus'):
            print(f"{r['label']} | " + ' | '.join(f"{v['awake_pct']}/{f(v['busy_pct'])}" for _, v in sorted(r['gpus'].items())))
if any(r.get('async') for r in rows):
    print()
    print('label (async) | hazards | resv pending% | reuse ms p50/p95 | submit->done us p50/p99/max | gpu copy us p50 | record+submit us p50 | export us p50 | fence import us p50 | slot wait us p50')
    for r in rows:
        a = r.get('async')
        if a:
            st = lambda k, q: f(a[k][q], 1 if k == 'reuse_ms' else 0)
            print(f"{r['label']} | {a['hazards']} | {f(a['resv_pending_pct'])} | {st('reuse_ms','p50')}/{st('reuse_ms','p95')} | {st('submit_to_done_us','p50')}/{st('submit_to_done_us','p99')}/{st('submit_to_done_us','max')} | {st('gpu_copy_us','p50')} | {st('record_submit_us','p50')} | {st('export_us','p50')} | {st('fence_import_us','p50')} | {st('slot_wait_us','p50')}")
