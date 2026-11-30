// Reports the renderer's requestAnimationFrame cadence once per second.
(() => {
  let last = performance.now(), n = 0, maxGap = 0, start = last;
  function tick(t) {
    const gap = t - last; last = t; n++; if (gap > maxGap) maxGap = gap;
    if (t - start >= 1000) {
      console.log(`SPIKE_RAF fps=${(n * 1000 / (t - start)).toFixed(1)} max_gap_ms=${maxGap.toFixed(1)} scrollY=${Math.round(scrollY)}`);
      start = t; n = 0; maxGap = 0;
    }
    requestAnimationFrame(tick);
  }
  requestAnimationFrame(tick);
})();
