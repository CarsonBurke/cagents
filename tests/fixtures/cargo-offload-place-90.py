"""A build's place in line as gate version 90 had it, before a build could give
way in line, for the tests of builds of older and newer gates in one line.
Computers and checkouts update at different times, so keep it as it was."""
import contextlib
import fcntl
import hashlib
import os
import time

PLACE_KEPT = 15 * 60
CALLER_SILENCE = 180


class Place:
    """A checkout's place in the line for a build slot: a file under
    `waiting` that says since when, locked while its build is in line. The
    earliest is next. The file of a build whose caller ended stays, unlocked,
    for the checkout's next build within PLACE_KEPT to take over.

    A build that got its slot is out of the line, but its place is held for as
    long, in case its caller is lost: in a `held-` file, whose time is when the
    caller was last heard. Its lease may be the last to learn of the loss, so
    the next build takes the place over once that is CALLER_SILENCE ago, or at
    once if it names the place as its caller's own.

    A file is complete once it appears, and its name is never used again, so
    who waits for a locked one waits for that very build. That is always an
    earlier one: no two wait for each other. One that gets in line `lead`
    seconds before it came passes those that came within them, and only those."""

    def __init__(self, base, checkout, lead=0):
        self.directory = os.path.join(base, "waiting")
        # Nothing can come back to the place of a build without a checkout.
        self.checkout = checkout and hashlib.sha256(checkout.encode()).hexdigest()[:24]
        self.lead = lead
        self.since = self.path = self.file = None
        self.held = self.returned = False

    @contextlib.contextmanager
    def changing(self):
        os.makedirs(self.directory, exist_ok=True)
        with open(os.path.join(self.directory, ".lock"), "a") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            yield

    def write(self, held=""):
        """The place's file, locked until it is closed."""
        new = os.path.join(self.directory, ".new")
        file = open(new, "w")
        fcntl.flock(file, fcntl.LOCK_EX)
        file.write(f"{self.since}\n")
        file.flush()
        self.path = os.path.join(self.directory, f"{held}{self.checkout or 'none'}-{os.urandom(8).hex()}")
        os.replace(new, self.path)
        return file

    def enter(self, lost=None):
        """Gets in line: where it was before, or at the earliest place its
        checkout left, or at the end. `lost` is since when the place is that
        this build's caller had when it lost its connection, if it did."""
        with self.changing():
            left = []
            for path, since, waiting in self.places():
                if waiting:
                    continue
                with contextlib.suppress(FileNotFoundError):
                    age = time.time() - os.stat(path).st_mtime
                    name = os.path.basename(path)
                    if since is None or age > PLACE_KEPT:
                        os.unlink(path)
                    elif name.startswith("held-") and age <= CALLER_SILENCE and since != lost:
                        continue
                    elif self.checkout and name.removeprefix("held-").startswith(f"{self.checkout}-"):
                        left.append((since, path))
            if self.since is None:
                self.since = time.time_ns() - self.lead * 10**9
                if left:
                    since, path = min(left)
                    self.since = min(self.since, since)
                    self.returned = True
                    os.unlink(path)
            self.file = self.write()

    def step_out(self):
        """Lets the others pass, for a slot or for a wait outside the line."""
        file, self.file = self.file, None
        self.held = False
        if self.path is not None:
            with contextlib.suppress(OSError):
                os.unlink(self.path)
        if file is not None:
            file.close()

    def hold(self):
        """Lets the others pass, for a slot, and holds the place in case the
        caller is lost."""
        self.step_out()
        if self.checkout and self.since is not None:
            with contextlib.suppress(OSError), self.changing():
                self.write("held-").close()
                self.held = True

    def heard(self):
        """The caller of a build that holds its place is still there."""
        if self.held:
            with contextlib.suppress(OSError):
                os.utime(self.path)

    def leave(self):
        """Lets the others pass, and leaves the place to the checkout's next
        build."""
        if not self.checkout:
            return self.step_out()
        with self.changing():
            # A grant may take it out of line at the same time.
            file = self.file
            if file is not None:
                os.utime(self.path)
                file.close()
            elif self.held:
                # The checkout's next build may have taken it over already.
                with contextlib.suppress(FileNotFoundError):
                    os.utime(self.path)
                    os.rename(self.path, os.path.join(
                        self.directory, os.path.basename(self.path).removeprefix("held-")))
            elif self.since is not None:
                self.write().close()

    def places(self):
        """Each place's file, since when it is, and whether its build is in
        line."""
        for name in os.listdir(self.directory):
            if name.startswith("."):
                continue
            path = os.path.join(self.directory, name)
            with contextlib.suppress(FileNotFoundError), open(path) as file:
                try:
                    fcntl.flock(file, fcntl.LOCK_SH | fcntl.LOCK_NB)
                    waiting = False
                except BlockingIOError:
                    waiting = True
                since = file.read().strip()
                yield path, int(since) if since.isdecimal() else None, waiting

    def wait(self, told):
        """Waits to be the first in line, telling `told` how many are ahead."""
        while ahead := sorted((since, path) for path, since, waiting in self.places()
                              if waiting and since is not None
                              and (since, path) < (self.since, self.path)):
            told(len(ahead))
            with contextlib.suppress(FileNotFoundError), open(ahead[-1][1]) as earlier:
                fcntl.flock(earlier, fcntl.LOCK_SH)
