#!/bin/bash
# What each terminal shows: 5,000 lines of coloured build output, then nothing.
awk 'BEGIN{for(i=1;i<=5000;i++)printf "\033[32m   Compiling\033[0m crate-%04d v0.%d.%d \033[2m(/home/dev/project/crates/crate-%04d)\033[0m target/debug/deps/libcrate_%04d.rlib\n",i,i%40,i%9,i,i}'
echo Finished
exec sleep 100000
