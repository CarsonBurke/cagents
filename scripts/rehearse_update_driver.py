#!/usr/bin/python3
"""Read settled frames in the rehearsal's private niri session."""
import hashlib
import importlib.machinery
import importlib.util
import json
from pathlib import Path
import sys
import time


UNSUPPORTED = 78
# Preserve the ordinary driver's hover delay and the minimum time of both
# stabilization passes (hover and observe). Recognize the resulting frame
# directly, so a busy compositor only has to settle and deliver it once.
HOVER_SETTLE_SECONDS = 0.4
FRAME_SETTLE_SECONDS = 0.7


def cached_ocr_tile(job):
    """Reuse the installed OCR reader's result for identical input and geometry."""
    path, x, y, confidence = job
    tile = Path(path)
    digest = hashlib.sha256(tile.read_bytes()).hexdigest()
    cached = ocr_cache / f'{x}-{y}-{confidence}-{digest}.json'
    try:
        result = json.loads(cached.read_text())
    except FileNotFoundError:
        result = read_ocr_tile(job)
        if result:
            cached.write_text(json.dumps(result))
    else:
        tile.unlink()
    return result


def cache_ocr_tiles(driver, directory):
    # ocr_runs owns the tiling, text detection and merge policy. Only memoize
    # its worker on versions with this interface, inside this helper process.
    if not callable(getattr(driver, '_ocr_tile', None)):
        return
    directory.mkdir(mode=0o700, exist_ok=True)
    if directory.is_symlink():
        raise RuntimeError('header OCR requires a private cache directory')
    global ocr_cache, read_ocr_tile
    ocr_cache, read_ocr_tile = directory, driver._ocr_tile
    driver._ocr_tile = cached_ocr_tile


def frame_key(image):
    rgb = image if image.mode == 'RGB' else image.convert('RGB')
    return f'{image.width}x{image.height}:{hashlib.sha256(rgb.tobytes()).hexdigest()}'


def load_driver(path):
    # Use the installed driver's input safety, niri IPC, capture and OCR. Older
    # installations and wrapper executables can still use the ordinary CLI.
    loader = importlib.machinery.SourceFileLoader('niri_harness', path)
    spec = importlib.util.spec_from_loader(loader.name, loader)
    driver = importlib.util.module_from_spec(spec)
    sys.modules[loader.name] = driver
    try:
        loader.exec_module(driver)
    except (ImportError, OSError, SyntaxError):
        return None
    required = ('load_session', 'session_awake', 'observe', 'emit', 'move_pointer', 'wait_stable', 'ocr_runs',
                'a11y_runs', 'merge_sources', 'frame_stats', 'PAINTED_MIN_VARIETY')
    return driver if all(hasattr(driver, name) for name in required) else None


def hover_observe(driver, session, window_id, x, y, known_frames):
    with driver.session_awake(session):
        def focused():
            window = session.niri_json('focused-window') or {}
            return window.get('id') == window_id

        if not focused():
            return None
        driver.move_pointer(session, x, y)
        time.sleep(HOVER_SETTLE_SECONDS)
        frame = driver.wait_stable(session, settle=FRAME_SETTLE_SECONDS)
        if not focused():
            return None
        key = frame_key(frame)
        known = key in known_frames
        if not known:
            variety, _ = driver.frame_stats(frame)
            if variety < driver.PAINTED_MIN_VARIETY:
                return None
        # AT-SPI can become available while the captured pixels stay the same.
        declared, _ = driver.a11y_runs(session)
        if known and not declared:
            return {'frame_key': key} if focused() else None
        runs = driver.ocr_runs(frame)
        if declared:
            runs = driver.merge_sources(declared, runs)
        if not focused():
            return None
        return {'frame_key': key, 'source': 'a11y+ocr' if declared else 'ocr',
                'runs': [vars(run) for run in runs]}


def main(driver_path, session_name, expected_root, command, *arguments):
    driver = load_driver(driver_path)
    if driver is None:
        return UNSUPPORTED
    session = driver.load_session(session_name)
    expected_root = Path(expected_root).resolve()
    runtime = expected_root.parent / 'rt'
    display = runtime / session.env['WAYLAND_DISPLAY']
    if (session.root.resolve() != expected_root or Path(session.socket).resolve().parent != runtime
            or display.resolve().parent != runtime or not session.alive()):
        raise RuntimeError('native observation requires the live rehearsal desktop')
    # The driver uses a process pool for OCR. On Python versions that default to
    # spawning or forking a server, workers cannot import its extensionless script.
    # This helper is a single-threaded Linux process with no long-lived state.
    import multiprocessing
    multiprocessing.set_start_method('fork')
    cache_ocr_tiles(driver, expected_root.parent / 'ocr-cache')
    if command == 'observe':
        with driver.session_awake(session):
            result = driver.observe(session, window_match=None, do_heal=False, with_text=True)
        driver.emit(result, '', as_json=True)
    elif command == 'move':
        x, y = map(int, arguments[0].split(','))
        with driver.session_awake(session):
            driver.move_pointer(session, x, y)
        print('true')
    else:
        window_id, x, y, *known_frames = arguments
        result = hover_observe(driver, session, int(window_id), int(x), int(y), known_frames)
        print(json.dumps(result))
    return 0


if __name__ == '__main__':
    sys.exit(main(*sys.argv[1:]))
