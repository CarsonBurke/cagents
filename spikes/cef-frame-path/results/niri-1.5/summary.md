label | paint fps | paint int p50/p99/max ms | late | cb us p50/p95/p99/max | gpu copy us p50/p95 | fence us p50 | import us p50 | src-signaled% | present fps | present int p50/p95/max | commit->present p50 | refresh ms | pool-exh | MPx copied | cpu% | blit-node gpu busy% | rAF
x11-raf-sync | 59.9 | 16.5/20.2/46.6 | 3 | 721/1010/1399/2471 | 415/465 | 546 | 1 | 100 | 60.2 | 16.8/17.5/53.7 | 16.9 | 0.0 | 1 | 4.10 | browser=7.0 gpu=11.2 renderer=6.2 | 20.4 | fps=60.0 max_gap_ms=16.8 scrollY=0
x11-raf-async | 59.9 | 16.7/21.0/32.7 | 2 | 220/457/1007/1638 | 0/0 | 0 | 1 | 100 | 60.7 | 16.8/17.6/22.5 | 16.8 | 0.0 | 1 | 4.10 | browser=8.0 gpu=11.4 renderer=6.4 | 21.1 | fps=60.0 max_gap_ms=16.8 scrollY=0
x11-scroll-sync | 60.1 | 16.8/29.0/44.0 | 6 | 798/1260/1652/5271 | 476/530 | 612 | 1 | 100 | 60.6 | 16.7/17.7/28.3 | 19.1 | 0.0 | 0 | 4.10 | browser=10.8 gpu=10.1 renderer=7.6 | 17.1 | fps=60.0 max_gap_ms=16.8 scrollY=19095
x11-scroll-async | 59.8 | 16.6/34.0/44.1 | 12 | 242/572/1375/2962 | 0/0 | 0 | 0 | 100 | 60.2 | 16.7/19.7/44.1 | 1.5 | 0.0 | 1 | 4.10 | browser=11.9 gpu=12.2 renderer=8.4 | 17.3 | fps=60.0 max_gap_ms=16.8 scrollY=19146
wl-raf-sync | 59.9 | 16.7/21.1/31.6 | 3 | 545/929/1709/5256 | 233/278 | 356 | 1 | 100 | 60.4 | 16.7/17.8/22.3 | 18.4 | 0.0 | 0 | 1.82 | browser=6.5 gpu=8.7 renderer=6.5 | 7.9 | fps=60.0 max_gap_ms=16.8 scrollY=0
wl-raf-async | 59.6 | 16.7/23.5/96.9 | 5 | 233/608/926/5245 | 0/0 | 0 | 0 | 100 | 60.1 | 16.7/18.6/91.0 | 10.6 | 0.0 | 0 | 1.82 | browser=7.1 gpu=9.5 renderer=6.7 | 8.0 | fps=60.0 max_gap_ms=16.8 scrollY=0
wl-scroll-sync | 59.6 | 16.7/28.0/197.7 | 11 | 658/1688/4005/14956 | 243/284 | 424 | 1 | 100 | 58.9 | 16.7/20.8/199.7 | 2.8 | 0.0 | 11 | 1.82 | browser=10.6 gpu=9.5 renderer=8.2 | 7.2 | fps=60.0 max_gap_ms=16.8 scrollY=18774
wl-scroll-async | 59.9 | 16.7/26.7/40.8 | 7 | 236/598/1042/1876 | 0/0 | 0 | 1 | 100 | 60.5 | 16.7/19.6/36.7 | 1.1 | 0.0 | 0 | 1.82 | browser=11.1 gpu=8.6 renderer=8.5 | 7.5 | fps=60.0 max_gap_ms=16.8 scrollY=19132
x11-raf-snap | 59.3 | 16.4/37.5/38.3 | 10 | 953/2027/3703/37731 | 502/589 | 678 | 1 | 100 | 58.8 | 16.7/22.9/68.9 | 5.3 | 0.0 | 6 | 4.10 | browser=10.4 gpu=14.6 renderer=8.4 | 20.3 | fps=60.0 max_gap_ms=16.8 scrollY=0
x11-dsf1-raf-snap | 59.7 | 16.5/35.6/49.5 | 6 | 818/1936/3715/20417 | 252/281 | 516 | 1 | 100 | 61.0 | 16.5/20.3/66.2 | 1.4 | 0.0 | 1 | 1.82 | browser=9.5 gpu=14.7 renderer=8.2 | 15.2 | fps=60.0 max_gap_ms=16.7 scrollY=0
wl-raf-snap | 59.8 | 16.7/39.8/55.0 | 7 | 738/2113/5264/20238 | 247/292 | 481 | 1 | 100 | 60.6 | 16.6/23.0/72.4 | 1.0 | 0.0 | 2 | 1.82 | browser=7.7 gpu=10.2 renderer=7.2 | 8.6 | fps=59.0 max_gap_ms=33.3 scrollY=0

label | renderD128 awake%/busy% | renderD129 awake%/busy%
x11-raf-sync | 100/0.2 | 100/20.4
x11-raf-async | 100/0.0 | 100/21.1
x11-scroll-sync | 100/0.0 | 100/17.1
x11-scroll-async | 100/0.0 | 100/17.3
wl-raf-sync | 100/9.6 | 100/7.9
wl-raf-async | 100/9.4 | 100/8.0
wl-scroll-sync | 100/7.5 | 100/7.2
wl-scroll-async | 100/7.4 | 100/7.5
x11-raf-snap | 100/0.0 | 100/20.3
x11-dsf1-raf-snap | 100/0.0 | 100/15.2
wl-raf-snap | 100/9.5 | 100/8.6

label (async) | hazards | resv pending% | reuse ms p50/p95 | submit->done us p50/p99/max | gpu copy us p50 | record+submit us p50 | export us p50 | fence import us p50 | slot wait us p50
x11-raf-async | 0 | 99.4 | 49.8/53.0 | 579/1725/4525 | 441 | 122 | 8 | 3 | 9
x11-scroll-async | 0 | 98.7 | 49.7/53.7 | 670/2378/11098 | 501 | 129 | 9 | 3 | 10
wl-raf-async | 0 | 98.5 | 48.4/52.1 | 490/3528/20601 | 234 | 118 | 9 | 3 | 8
wl-scroll-async | 0 | 98.5 | 33.1/35.9 | 414/3848/7655 | 242 | 125 | 9 | 3 | 9
