label | paint fps | paint int p50/p99/max ms | late | cb us p50/p95/p99/max | gpu copy us p50/p95 | fence us p50 | import us p50 | src-signaled% | present fps | present int p50/p95/max | commit->present p50 | refresh ms | pool-exh | MPx copied | cpu% | blit-node gpu busy% | rAF
wlnfi-raf-async | 60.0 | 16.7/17.1/33.2 | 1 | 209/236/286/845 | 0/0 | 0 | 0 | 100 | 60.4 | 16.8/17.5/32.8 | 8.7 | 0.0 | 0 | 4.10 | browser=6.6 gpu=8.3 renderer=6.1 | 9.6 | fps=60.0 max_gap_ms=16.8 scrollY=0
wlnfi-raf-snap | 60.1 | 16.7/17.0/18.6 | 0 | 720/762/860/1224 | 425/452 | 549 | 1 | 100 | 60.6 | 16.8/17.6/47.1 | 6.3 | 0.0 | 2 | 4.10 | browser=6.2 gpu=7.7 renderer=5.7 | 9.0 | fps=60.0 max_gap_ms=16.8 scrollY=0
wlnfv-raf-async | 0.0 | -/-/- | 0 | -/-/-/- | -/- | - | - | 0 | 0.0 | -/-/- | - | 0.0 | 0 | -0.00 | browser=4.2 gpu=6.2 renderer=6.6 | 3.0 | fps=60.0 max_gap_ms=16.8 scrollY=0
wlnfv-raf-snap | 0.0 | -/-/- | 0 | -/-/-/- | -/- | - | - | 0 | 0.0 | -/-/- | - | 0.0 | 0 | -0.00 | browser=5.5 gpu=6.7 renderer=7.0 | 3.4 | fps=60.0 max_gap_ms=16.8 scrollY=0
wlnfd-raf-async | 59.7 | 16.7/29.6/46.6 | 9 | 258/823/2095/24751 | 0/0 | 0 | 0 | 100 | 60.1 | 16.6/21.1/44.3 | 1.5 | 0.0 | 0 | 4.10 | browser=8.7 gpu=15.9 renderer=8.2 | 31.4 | fps=60.0 max_gap_ms=16.8 scrollY=0
wlnfd-raf-snap | 60.1 | 16.6/32.3/95.0 | 3 | 1093/1971/5995/17454 | 491/549 | 795 | 1 | 100 | 58.9 | 16.8/19.7/96.6 | 1.9 | 0.0 | 10 | 4.10 | browser=9.9 gpu=18.6 renderer=8.2 | 30.5 | fps=59.0 max_gap_ms=33.3 scrollY=0

label | renderD128 awake%/busy% | renderD129 awake%/busy%
wlnfi-raf-async | 100/18.6 | 100/9.6
wlnfi-raf-snap | 100/18.6 | 100/9.0
wlnfv-raf-async | 100/0.1 | 100/3.0
wlnfv-raf-snap | 100/0.0 | 100/3.4
wlnfd-raf-async | 100/0.1 | 100/31.4
wlnfd-raf-snap | 100/0.0 | 100/30.5

label (async) | hazards | resv pending% | reuse ms p50/p95 | submit->done us p50/p99/max | gpu copy us p50 | record+submit us p50 | export us p50 | fence import us p50 | slot wait us p50
wlnfi-raf-async | 0 | 100.0 | 49.8/50.1 | 552/829/1770 | 435 | 116 | 8 | 2 | 8
wlnfv-raf-async | 0 | 0.0 | -/- | -/-/- | - | - | - | - | -
wlnfd-raf-async | 0 | 98.5 | 49.7/54.8 | 728/3607/23578 | 499 | 135 | 10 | 3 | 10
