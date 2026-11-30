label | paint fps | paint int p50/p99/max ms | late | cb us p50/p95/p99/max | gpu copy us p50/p95 | fence us p50 | import us p50 | src-signaled% | present fps | present int p50/p95/max | commit->present p50 | refresh ms | pool-exh | MPx copied | cpu% | blit-node gpu busy% | rAF
wlnf-raf-sync | 60.0 | 16.7/19.3/27.1 | 1 | 1084/1892/2250/4527 | 500/563 | 866 | 1 | 100 | 60.6 | 16.7/18.5/29.2 | 1.1 | 0.0 | 0 | 4.10 | browser=7.3 gpu=11.0 renderer=7.2 | 9.7 | fps=60.0 max_gap_ms=16.8 scrollY=0
wlnf-raf-async | 59.9 | 16.7/19.2/22.8 | 0 | 235/404/572/784 | 0/0 | 0 | 0 | 100 | 60.4 | 16.8/17.8/21.5 | 12.8 | 0.0 | 0 | 4.10 | browser=7.1 gpu=10.3 renderer=7.0 | 9.5 | fps=60.0 max_gap_ms=16.8 scrollY=0
wlnf-scroll-async | 59.9 | 16.7/19.8/37.1 | 2 | 245/566/830/14002 | 0/0 | 0 | 0 | 100 | 60.3 | 16.6/18.7/41.8 | 1.5 | 0.0 | 1 | 4.10 | browser=10.7 gpu=9.4 renderer=8.3 | 8.7 | fps=60.0 max_gap_ms=16.8 scrollY=19250
wlnf-raf-snap | 60.0 | 16.7/18.3/21.8 | 0 | 748/1100/1549/2346 | 433/471 | 564 | 1 | 100 | 60.7 | 16.8/17.7/46.2 | 2.3 | 0.0 | 1 | 4.10 | browser=7.5 gpu=9.5 renderer=6.7 | 8.3 | fps=60.0 max_gap_ms=16.8 scrollY=0

label | renderD128 awake%/busy% | renderD129 awake%/busy%
wlnf-raf-sync | 100/18.1 | 100/9.7
wlnf-raf-async | 100/18.1 | 100/9.5
wlnf-scroll-async | 100/16.9 | 100/8.7
wlnf-raf-snap | 100/18.2 | 100/8.3

label (async) | hazards | resv pending% | reuse ms p50/p95 | submit->done us p50/p99/max | gpu copy us p50 | record+submit us p50 | export us p50 | fence import us p50 | slot wait us p50
wlnf-raf-async | 0 | 100.0 | 49.7/50.8 | 964/2370/5916 | 470 | 131 | 9 | 3 | 9
wlnf-scroll-async | 0 | 99.8 | 48.8/50.9 | 794/6652/13288 | 508 | 130 | 9 | 3 | 9
