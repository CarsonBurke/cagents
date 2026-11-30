label | paint fps | paint int p50/p99/max ms | late | cb us p50/p95/p99/max | gpu copy us p50/p95 | fence us p50 | import us p50 | src-signaled% | present fps | present int p50/p95/max | commit->present p50 | refresh ms | pool-exh | MPx copied | cpu% | blit-node gpu busy% | rAF
raf-sync | 59.8 | 16.7/26.2/31.0 | 6 | 582/1293/2539/13440 | 260/304 | 397 | 1 | 100 | 60.2 | 16.7/16.7/33.3 | 4.9 | 16.667 | 0 | 2.07 | browser=5.2 gpu=8.8 renderer=6.5 | 11.9 | fps=60.0 max_gap_ms=16.8 scrollY=0
raf-async | 59.6 | 16.7/26.1/60.0 | 8 | 217/461/990/3414 | 0/0 | 0 | 0 | 100 | 60.0 | 16.7/16.7/50.0 | 20.8 | 16.667 | 0 | 2.07 | browser=6.1 gpu=9.0 renderer=6.6 | 11.8 | fps=60.0 max_gap_ms=16.8 scrollY=0
scroll-sync | 60.0 | 16.7/23.4/60.1 | 4 | 532/1039/1381/3050 | 240/282 | 363 | 1 | 100 | 60.3 | 16.7/16.7/50.0 | 5.1 | 16.667 | 0 | 2.07 | browser=8.6 gpu=7.1 renderer=7.4 | 11.2 | fps=60.0 max_gap_ms=16.8 scrollY=19087
scroll-async | 59.8 | 16.6/25.4/46.6 | 6 | 225/572/1164/12969 | 0/0 | 0 | 0 | 100 | 60.2 | 16.7/16.7/50.0 | 19.4 | 16.667 | 0 | 2.07 | browser=9.3 gpu=8.2 renderer=8.1 | 11.3 | fps=60.0 max_gap_ms=16.7 scrollY=19193
raf165-sync | 164.0 | 6.1/10.2/24.0 | 19 | 564/1151/1990/23006 | 252/296 | 379 | 1 | 100 | 60.5 | 16.7/16.7/33.3 | 16.5 | 16.667 | 0 | 2.07 | browser=12.1 gpu=23.5 renderer=16.8 | 14.8 | fps=165.0 max_gap_ms=6.2 scrollY=0
raf165-async | 162.1 | 6.0/11.5/43.7 | 62 | 227/708/1549/10890 | 0/0 | 0 | 0 | 100 | 60.8 | 16.7/16.7/33.3 | 17.6 | 16.667 | 5 | 2.07 | browser=13.9 gpu=26.1 renderer=18.5 | 15.0 | fps=162.0 max_gap_ms=18.2 scrollY=0
video-async | 59.6 | 16.7/24.1/72.3 | 3 | 233/664/1268/4957 | 0/0 | 0 | 0 | 100 | 60.2 | 16.7/16.7/66.7 | 20.4 | 16.667 | 0 | 2.07 | browser=5.4 gpu=11.1 renderer=44.9 | 10.6 | fps=60.0 max_gap_ms=16.8 scrollY=0
spinner-async | 58.8 | 16.7/37.7/85.6 | 8 | 230/474/930/7636 | 0/0 | 0 | 1 | 100 | 59.0 | 16.7/16.7/83.3 | 7.6 | 16.667 | 5 | 0.01 | browser=6.5 gpu=7.5 renderer=5.6 | 9.3 | fps=59.0 max_gap_ms=33.3 scrollY=0
raf-async-snap | 60.0 | 16.6/21.3/25.0 | 0 | 227/525/1120/2279 | 0/0 | 0 | 0 | 100 | 60.2 | 16.7/16.7/100.0 | 8.1 | 16.667 | 4 | 2.07 | browser=6.7 gpu=9.6 renderer=6.8 | 11.8 | fps=60.0 max_gap_ms=16.8 scrollY=0

label (async) | hazards | resv pending% | reuse ms p50/p95 | submit->done us p50/p99/max | gpu copy us p50 | record+submit us p50 | export us p50 | fence import us p50 | slot wait us p50
raf-async | 0 | 98.5 | 49.8/53.2 | 385/2290/4321 | 267 | 118 | 9 | 3 | 8
scroll-async | 0 | 99.4 | 48.5/52.2 | 426/3830/13322 | 271 | 121 | 9 | 3 | 9
raf165-async | 0 | 98.1 | 17.9/21.3 | 552/3528/18736 | 272 | 120 | 10 | 3 | 8
video-async | 0 | 98.3 | 49.6/54.5 | 522/4682/7358 | 277 | 126 | 9 | 3 | 9
spinner-async | 0 | 93.4 | 49.7/56.2 | 180/4459/34599 | 14 | 126 | 9 | 3 | 9
raf-async-snap | 0 | 98.1 | 49.7/52.7 | 528/2084/6402 | 270 | 123 | 9 | 3 | 8
