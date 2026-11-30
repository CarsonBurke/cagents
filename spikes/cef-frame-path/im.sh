#!/bin/sh
# Started by KWin (--inputmethod): the prototype's scripted input method.
# KWin's children do not inherit the inner script's library path.
export LD_LIBRARY_PATH="$(dirname "$SPIKE_EXE")${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
exec "$SPIKE_EXE" --spike-input-method
