label | paint fps | paint int p50/p99/max ms | late | cb us p50/p95/p99/max | gpu copy us p50/p95 | fence us p50 | import us p50 | src-signaled% | present fps | present int p50/p95/max | commit->present p50 | refresh ms | pool-exh | MPx copied | cpu% | blit-node gpu busy% | rAF
raf-sync | 59.8 | 16.6/23.1/44.3 | 4 | 1740/2896/4402/12342 | 1013/1171 | 1261 | 1 | 100 | 60.6 | 16.7/16.7/33.3 | 5.5 | 16.667 | 0 | 8.29 | browser=6.5 gpu=11.1 renderer=7.6 | 21.8 | fps=60.0 max_gap_ms=16.7 scrollY=0
raf-async | 59.9 | 16.6/20.9/23.3 | 0 | 220/507/1159/1648 | 0/0 | 0 | 0 | 100 | 60.4 | 16.7/16.7/33.3 | 11.2 | 16.667 | 0 | 8.29 | browser=6.6 gpu=10.6 renderer=6.9 | 21.9 | fps=60.0 max_gap_ms=16.8 scrollY=0
scroll-sync | 59.7 | 16.6/24.1/53.7 | 5 | 1737/2923/4422/7332 | 1049/1224 | 1264 | 1 | 100 | 60.2 | 16.7/16.7/50.0 | 10.7 | 16.667 | 0 | 8.29 | browser=10.2 gpu=9.5 renderer=8.0 | 19.6 | fps=60.0 max_gap_ms=16.8 scrollY=16843
scroll-async | 59.8 | 16.6/28.2/56.3 | 8 | 249/625/1251/1908 | 0/0 | 0 | 0 | 100 | 59.2 | 16.7/16.7/83.3 | 25.5 | 16.667 | 6 | 8.29 | browser=11.1 gpu=10.2 renderer=8.6 | 20.4 | fps=60.0 max_gap_ms=16.8 scrollY=18781
raf165-async | 148.4 | 6.0/32.4/150.3 | 75 | 238/1248/2233/10042 | 0/0 | 0 | 0 | 100 | 58.1 | 16.7/16.7/133.3 | 19.6 | 16.667 | 15 | 8.29 | browser=13.7 gpu=37.7 renderer=21.3 | 32.8 | fps=151.1 max_gap_ms=36.4 scrollY=0
default-raf | 0.0 | -/-/- | 0 | -/-/-/- | -/- | - | - | 0 | 0.0 | -/-/- | - | 0.0 | 0 | -0.00 | browser=5.3 gpu=6.3 renderer=6.3 | 11.0 | fps=60.0 max_gap_ms=16.8 scrollY=0
nodcc-raf | 59.9 | 16.7/22.6/42.6 | 1 | 2799/4439/6249/8443 | 952/1081 | 2404 | 2 | 100 | 60.6 | 16.7/16.7/33.3 | 27.1 | 16.667 | 0 | 8.29 | browser=9.0 gpu=15.7 renderer=6.9 | 59.3 | fps=60.0 max_gap_ms=16.8 scrollY=0
nodcc-scroll | 60.1 | 16.7/23.2/71.8 | 5 | 1696/2870/5224/16785 | 995/1180 | 1395 | 2 | 100 | 60.2 | 16.7/16.7/66.7 | 16.1 | 16.667 | 0 | 8.29 | browser=11.7 gpu=14.1 renderer=8.2 | 44.7 | fps=60.0 max_gap_ms=16.8 scrollY=19113
nodcc-raf-async | 59.5 | 16.7/28.7/91.1 | 8 | 440/722/980/1813 | 0/0 | 0 | 1 | 100 | 59.8 | 16.7/16.7/83.3 | 29.7 | 16.667 | 2 | 8.29 | browser=9.3 gpu=18.3 renderer=7.7 | 65.5 | fps=60.0 max_gap_ms=16.8 scrollY=0
gpuinfo-flags | 0.0 | -/-/- | 0 | -/-/-/- | -/- | - | - | 0 | 0.0 | -/-/- | - | 0.0 | 0 | -0.00 | browser=8.8 | 7.0 | SPIKE_DUMP
gpuinfo-nodcc | 0.0 | -/-/- | 0 | -/-/-/- | -/- | - | - | 0 | 0.0 | -/-/- | - | 0.0 | 0 | -0.00 | browser=7.8 | 7.0 | SPIKE_DUMP
gpuinfo-default | 0.0 | -/-/- | 0 | -/-/-/- | -/- | - | - | 0 | 0.0 | -/-/- | - | 0.0 | 0 | -0.00 | browser=7.9 renderer=1.0 | 7.0 | SPIKE_DUMP

label (async) | hazards | resv pending% | reuse ms p50/p95 | submit->done us p50/p99/max | gpu copy us p50 | record+submit us p50 | export us p50 | fence import us p50 | slot wait us p50
raf-async | 0 | 100.0 | 49.8/52.6 | 1362/3105/4087 | 1039 | 117 | 8 | 3 | 8
scroll-async | 0 | 99.8 | 49.7/55.8 | 1655/5136/10919 | 1150 | 131 | 9 | 3 | 8
raf165-async | 0 | 99.1 | 20.9/40.6 | 1533/8602/31483 | 1283 | 115 | 9 | 3 | 9
nodcc-raf-async | 0 | 99.8 | 49.5/55.0 | 3083/11538/18057 | 982 | 245 | 11 | 4 | 16
