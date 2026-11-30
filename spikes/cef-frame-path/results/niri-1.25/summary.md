label | paint fps | paint int p50/p99/max ms | late | cb us p50/p95/p99/max | gpu copy us p50/p95 | fence us p50 | import us p50 | src-signaled% | present fps | present int p50/p95/max | commit->present p50 | refresh ms | pool-exh | MPx copied | cpu% | blit-node gpu busy% | rAF
x11-raf-sync | 59.6 | 16.6/32.0/56.9 | 11 | 1007/2254/6815/21655 | 519/625 | 753 | 1 | 100 | 59.9 | 16.6/21.7/68.5 | 1.0 | 0.0 | 2 | 4.10 | browser=8.9 gpu=15.0 renderer=7.9 | 22.8 | fps=59.0 max_gap_ms=33.3 scrollY=0
x11-raf-async | 59.5 | 16.7/37.2/83.5 | 9 | 240/789/2192/10039 | 0/0 | 0 | 0 | 100 | 59.1 | 16.8/20.7/85.1 | 1.5 | 0.0 | 9 | 4.10 | browser=9.0 gpu=14.0 renderer=7.6 | 21.5 | fps=59.0 max_gap_ms=33.3 scrollY=0
x11-scroll-sync | 52.9 | 16.4/43.6/741.8 | 14 | 830/2158/4094/9662 | 494/589 | 634 | 1 | 100 | 51.1 | 16.6/23.6/744.3 | 1.8 | 0.0 | 17 | 4.10 | browser=10.2 gpu=12.7 renderer=7.5 | 16.0 | fps=58.0 max_gap_ms=33.3 scrollY=18556
x11-scroll-async | 60.0 | 16.6/25.5/27.7 | 6 | 244/727/1465/4088 | 0/0 | 0 | 1 | 100 | 60.6 | 16.7/19.7/38.3 | 5.4 | 0.0 | 0 | 4.10 | browser=11.8 gpu=11.1 renderer=8.1 | 17.7 | fps=60.0 max_gap_ms=16.8 scrollY=18894
wl-raf-sync | 59.9 | 16.7/22.3/108.0 | 3 | 624/1072/1966/5617 | 313/354 | 436 | 1 | 100 | 60.0 | 16.8/17.8/98.0 | 8.3 | 0.0 | 4 | 2.62 | browser=6.2 gpu=8.9 renderer=6.2 | 8.6 | fps=60.0 max_gap_ms=16.8 scrollY=0
wl-raf-async | 59.5 | 16.6/23.3/95.8 | 2 | 244/671/1598/2500 | 0/0 | 0 | 0 | 100 | 59.8 | 16.7/19.8/111.4 | 8.2 | 0.0 | 2 | 2.62 | browser=7.5 gpu=10.2 renderer=7.0 | 9.2 | fps=60.0 max_gap_ms=16.8 scrollY=0
wl-scroll-sync | 59.6 | 16.7/29.9/49.9 | 8 | 730/2316/5443/43192 | 324/381 | 509 | 1 | 100 | 59.9 | 16.8/21.1/64.9 | 1.3 | 0.0 | 0 | 2.62 | browser=10.2 gpu=8.3 renderer=7.8 | 7.8 | fps=60.0 max_gap_ms=16.8 scrollY=18793
wl-scroll-async | 57.2 | 16.6/20.6/142.1 | 2 | 208/311/489/4945 | 0/0 | 0 | 0 | 100 | 57.1 | 16.7/18.7/142.9 | 2.6 | 0.0 | 6 | 2.62 | browser=10.4 gpu=7.5 renderer=7.3 utility:NetworkService=0.6 | 7.2 | fps=60.0 max_gap_ms=16.8 scrollY=16623
x11-raf-snap | 59.8 | 16.6/44.9/66.7 | 8 | 783/2585/9297/53740 | 450/508 | 583 | 1 | 100 | 59.0 | 16.8/22.4/68.3 | 3.1 | 0.0 | 4 | 4.10 | browser=9.0 gpu=14.2 renderer=6.7 | 15.8 | fps=60.0 max_gap_ms=16.8 scrollY=0
x11-dsf1-raf-snap | 59.9 | 16.7/19.7/27.6 | 1 | 613/780/1601/5284 | 311/353 | 440 | 1 | 100 | 61.1 | 16.8/17.5/28.1 | 8.5 | 0.0 | 0 | 2.62 | browser=7.4 gpu=9.9 renderer=6.2 | 17.8 | fps=60.0 max_gap_ms=16.8 scrollY=0
wl-raf-snap | 59.9 | 16.7/26.3/35.2 | 3 | 647/1271/1628/2750 | 325/377 | 455 | 1 | 100 | 60.4 | 16.8/18.4/34.9 | 11.7 | 0.0 | 0 | 2.62 | browser=7.0 gpu=9.7 renderer=7.2 | 8.7 | fps=60.0 max_gap_ms=16.8 scrollY=0

label | renderD128 awake%/busy% | renderD129 awake%/busy%
x11-raf-sync | 100/0.1 | 100/22.8
x11-raf-async | 100/0.0 | 100/21.5
x11-scroll-sync | 100/0.0 | 100/16.0
x11-scroll-async | 100/0.0 | 100/17.7
wl-raf-sync | 100/12.2 | 100/8.6
wl-raf-async | 100/12.4 | 100/9.2
wl-scroll-sync | 100/10.6 | 100/7.8
wl-scroll-async | 100/11.4 | 100/7.2
x11-raf-snap | 100/0.0 | 100/15.8
x11-dsf1-raf-snap | 100/0.0 | 100/17.8
wl-raf-snap | 100/12.2 | 100/8.7

label (async) | hazards | resv pending% | reuse ms p50/p95 | submit->done us p50/p99/max | gpu copy us p50 | record+submit us p50 | export us p50 | fence import us p50 | slot wait us p50
x11-raf-async | 0 | 98.5 | 49.9/57.7 | 695/3403/31815 | 489 | 129 | 9 | 3 | 9
x11-scroll-async | 0 | 99.0 | 49.7/53.4 | 675/2987/6937 | 519 | 128 | 9 | 3 | 10
wl-raf-async | 0 | 97.7 | 49.7/53.8 | 604/3915/14188 | 352 | 128 | 10 | 3 | 8
wl-scroll-async | 0 | 100.0 | 33.1/36.1 | 437/1414/3803 | 322 | 115 | 8 | 3 | 8
