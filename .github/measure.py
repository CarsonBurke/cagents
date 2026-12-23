"""Memory of the link's processes, on loopback, with a stand-in SSH server."""
import json, os, pathlib, secrets, socket, subprocess, sys, tempfile, threading, time

program = os.path.abspath(sys.argv[1])
root = pathlib.Path(tempfile.mkdtemp())
os.chmod(root, 0o700)


def private(path, data):
    path.write_bytes(data)
    path.chmod(0o600)


def public(seed):
    der = bytes.fromhex("302e020100300506032b657004220420") + seed
    return subprocess.run(["openssl", "pkey", "-inform", "DER", "-pubout", "-outform", "DER"],
                          input=der, stdout=subprocess.PIPE, check=True).stdout[-32:].hex()


def memory(pid):
    text = pathlib.Path(f"/proc/{pid}/smaps_rollup").read_text()
    found = {line.split(":")[0]: int(line.split()[1]) for line in text.splitlines()[1:]}
    return {name: found[name] for name in ("Rss", "Pss", "Private_Dirty", "Anonymous")}


server = socket.create_server(("127.0.0.1", 0))


def echo(client):
    client.sendall(b"SSH-2.0-test\r\n")
    while data := client.recv(65536):
        client.sendall(data)


def accept():
    while True:
        threading.Thread(target=echo, args=(server.accept()[0],), daemon=True).start()


threading.Thread(target=accept, daemon=True).start()
probe = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
probe.bind(("127.0.0.1", 0))
udp = probe.getsockname()[1]
probe.close()
host, laptop = secrets.token_bytes(32), secrets.token_bytes(32)
access, link = root / "access", root / "link"
access.mkdir(mode=0o700)
link.mkdir(mode=0o700)
settings = root / "settings.toml"
settings.write_text("computer_links = true\n")
private(access / "endpoint.key", host)
private(link / "endpoint.key", laptop)
private(access / "access.json", json.dumps({
    "enabled": True, "ssh_port": server.getsockname()[1], "udp_port": udp,
    "computers": [{"id": public(laptop), "name": "laptop", "ssh_key": "", "paired": 0}]}).encode())
private(link / "link.json", json.dumps({
    "peer": public(host), "user": "me", "addresses": [f"127.0.0.1:{udp}"]}).encode())

serve = subprocess.Popen([program, "serve", "--access", access, "--socket", root / "s" / "serve.sock",
                          "--settings", settings])
time.sleep(5)
print("serve, idle (kB):", memory(serve.pid))


def connect():
    ours, theirs = socket.socketpair()
    with theirs:
        done = subprocess.run(["/usr/bin/time", "-f", "connect: %M kB at most, %e s", program, "connect",
                               "--link", link, "--socket", root / "t.sock", "--settings", settings,
                               "--linger", "60"], stdout=theirs, check=True)
    _, descriptors, _, _ = socket.recv_fds(ours, 1, 1)
    stream = socket.socket(fileno=descriptors[0])
    assert stream.recv(14) == b"SSH-2.0-test\r\n"
    return stream


streams = [connect()]
tunnel = int(subprocess.run(["pgrep", "-f", f"{program} tunnel"], stdout=subprocess.PIPE, check=True).stdout)
time.sleep(2)
print("tunnel, one connection:", memory(tunnel))
print("serve, one connection:", memory(serve.pid))
streams += [connect() for _ in range(9)]
for stream in streams:
    threading.Thread(target=stream.sendall, args=(bytes(1 << 20),), daemon=True).start()
for stream in streams:
    left = 1 << 20
    while left:
        left -= len(stream.recv(min(left, 65536)))
time.sleep(2)
print("tunnel, ten connections after 1 MiB each way on every one:", memory(tunnel))
print("serve, the same:", memory(serve.pid))
print("tunnels running:", len(subprocess.run(["pgrep", "-f", f"{program} tunnel"], stdout=subprocess.PIPE).stdout.split()))
os.kill(tunnel, 15)
serve.terminate()
serve.wait()
