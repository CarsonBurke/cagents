label | paint fps | paint int p50/p99/max ms | late | cb us p50/p95/p99/max | gpu copy us p50/p95 | fence us p50 | import us p50 | src-signaled% | present fps | present int p50/p95/max | commit->present p50 | refresh ms | pool-exh | MPx copied | cpu% | blit-node gpu busy% | rAF
wlnf-raf-sync | 59.8 | 16.7/22.4/42.9 | 5 | 813/1528/1944/4134 | 462/556 | 603 | 1 | 100 | 60.5 | 16.8/18.4/30.5 | 16.9 | 0.0 | 0 | 4.10 | browser=6.7 gpu=10.3 renderer=7.4 | 9.6 | fps=60.0 max_gap_ms=16.8 scrollY=0
wlnf-raf-async | 59.9 | 16.7/20.0/21.6 | 0 | 214/284/479/1269 | 0/0 | 0 | 0 | 100 | 60.4 | 16.8/17.5/21.4 | 19.9 | 0.0 | 0 | 4.10 | browser=6.6 gpu=9.3 renderer=6.2 | 9.7 | fps=60.0 max_gap_ms=16.8 scrollY=0
wlnf-scroll-async | 59.8 | 16.6/24.3/42.1 | 5 | 227/422/642/1155 | 0/0 | 0 | 0 | 100 | 60.4 | 16.8/18.0/41.3 | 13.0 | 0.0 | 0 | 4.10 | browser=10.4 gpu=8.9 renderer=8.4 | 8.8 | fps=60.0 max_gap_ms=16.8 scrollY=18935
wlnf-raf-snap | 59.8 | 16.7/27.1/203.5 | 3 | 768/1265/2193/7759 | 448/549 | 594 | 1 | 100 | 58.3 | 16.7/18.2/189.6 | 0.6 | 0.0 | 9 | 4.10 | browser=7.0 gpu=11.7 renderer=6.0 | 9.6 | fps=60.0 max_gap_ms=16.8 scrollY=0

label | renderD128 awake%/busy% | renderD129 awake%/busy%
wlnf-raf-sync | 100/18.4 | 100/9.6
wlnf-raf-async | 100/18.4 | 100/9.7
wlnf-scroll-async | 100/17.3 | 100/8.8
wlnf-raf-snap | 100/18.5 | 100/9.6

label (async) | hazards | resv pending% | reuse ms p50/p95 | submit->done us p50/p99/max | gpu copy us p50 | record+submit us p50 | export us p50 | fence import us p50 | slot wait us p50
wlnf-raf-async | 0 | 100.0 | 33.1/34.2 | 555/1306/2623 | 439 | 120 | 9 | 3 | 9
wlnf-scroll-async | 0 | 99.8 | 49.7/51.7 | 618/2870/5132 | 492 | 124 | 9 | 3 | 9
