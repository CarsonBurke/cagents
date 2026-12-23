# Computer links

A computer link lets one of your computers open another as a
[device](devices.md) from any network, without an SSH account set up for it, a
forwarded port or a VPN. The two are paired once. After that cagents carries its
usual SSH connection to the other computer through an encrypted tunnel.

Links are off until you turn them on, and are not in release packages yet: they
need `cagents-link` beside the `cagents` executable, which a checkout builds with
`scripts/cargo-gate build --release -p cagents-link --features engine`. They have been tested between processes on one computer, not yet across the internet.

- [Pairing two computers](#pairing-two-computers)
- [Addresses and relays](#addresses-and-relays)
- [How a connection is made](#how-a-connection-is-made)
- [When it doesn't connect](#when-it-doesnt-connect)
- [Files](#files)
- [Threat model](#threat-model)

## Pairing two computers

The computer to be reached needs Linux with systemd and a running SSH server.
On it, in a system terminal outside cagents:

```console
cagents remote-access on
cagents remote-access invite
```

The first turns on the `computer_links` setting and installs a systemd user unit
that waits for paired computers. The second shows an invitation, which works once
and for five minutes. On the other computer:

```console
cagents device pairing on
cagents device pair
```

Paste the invitation. Both computers then show a six-digit code. Compare the two
and answer on each. The other computer is now a device: open it from the device
menu or with `cagents --device NAME ui`.

`cagents remote-access status` lists the paired computers and says what keeps
them out, such as a stopped SSH server. `cagents remote-access remove NAME` takes
one off the list, and `cagents remote-access off` keeps everyone out until you
turn it on again. On the other computer, `cagents device unpair NAME` deletes its
keys, and `cagents device pairing off` ends its links and keeps them saved.

Agents cannot run any of these commands except `remote-access status`.

## Addresses and relays

A link tries the addresses the other computer had when the two were paired, such
as those on your home network. Away from there it needs a relay, a server both
computers can reach that passes the encrypted packets on. cagents has none of its
own and uses none of iroh's public ones. Name yours before pairing:

```console
cagents remote-access on --relay https://relay.example.com
```

When both computers reach the relay, iroh also looks for a direct path and moves
to it. `--address IP:PORT` adds an address this computer cannot see itself, such
as a forwarded port's. Addresses and relays are saved while pairing and not
updated after: pair again when they change.

## How a connection is made

`cagents-link serve` runs on the computer being reached. On the other one, SSH runs
`cagents-link connect` as its `ProxyCommand`. That finds the tunnel to the other
computer, or starts it, and passes SSH a socket into it. There is one tunnel per
computer. Every window, the daemon and each command share it, and it ends when
nothing has used it for a while.

The tunnel is a QUIC connection made by [iroh](https://github.com/n0-computer/iroh).
Each end has an Ed25519 key, and its public half is the computer's ID. SSH runs
inside, unchanged: it checks the host keys saved while pairing and signs in with a
key made for this link alone. It reads nothing from `~/.ssh`.

After a sleep of 30 seconds or more the tunnel ends, which has cagents reconnect at
once instead of waiting for a connection the other computer has forgotten. After a
shorter sleep or a change of network, iroh looks for a new path and the
connections go on.

## When it doesn't connect

A failure is reported as the tunnel saw it, not as SSH words it:

| What it says | What it means |
| --- | --- |
| links to other computers are turned off on this one | `computer_links` is off here |
| this computer isn't connected to a network | There is no route out of this computer |
| it didn't answer | It is off, asleep or offline, remote access is off there, or no saved address or relay leads to it |
| it no longer accepts this computer | It answered, and this computer is not on its list |
| its SSH server isn't running | It let this computer in, and nothing answered at its SSH port |
| its SSH server doesn't accept this computer's key | The line for this computer is gone from `authorized_keys` there, or sshd is set up to ignore it |
| its SSH server isn't the one this computer was paired with | Its SSH host keys changed |

## Files

In cagents' data directory (`~/.local/share/cagents` on Linux), readable only by you:

| Path | Contents |
| --- | --- |
| `remote-access/endpoint.key` | This computer's own key, when it lets others in |
| `remote-access/access.json` | The computers it lets in, its ports and its relays |
| `links/ID/` | One computer this one reaches: this computer's two keys for it, its host keys, account, addresses and relays |

The line for each paired computer in `~/.ssh/authorized_keys` ends in
`cagents-computer NAME`. In `devices.json` a paired computer's profile has a
`carrier` of kind `ssh-over-iroh` with the computer's ID, and no `host`.

## Threat model

### What is protected

A paired computer can open a shell here as you. So the thing to protect is who
that is: nobody else may get in, and a computer you remove must be out at once.
What passes between two computers must be readable to neither the network nor a
relay.

### Who can dial

Anyone who can send packets to this computer's UDP port, or who knows its ID and
its relay. The answer is a refusal unless their ID is on the list in
`access.json`:

1. The TLS 1.3 handshake proves that the caller has the private key of the ID it
   claims.
2. The ID is looked up before anything the caller sends is read. The list is read
   again for each connection and each stream. If it is missing, unreadable, open
   to other users or has a field this version doesn't know, nobody gets in. Nor
   does anybody while the setting is off or can't be read.
3. A caller not on the list is told so, inside the encrypted connection, and
   disconnected.
4. A listed caller gets a stream to the SSH server's port on this computer, and to
   nothing else: the protocol has no way to name another address or port.
5. sshd then authenticates the caller by its key as it would anyone.

Pairing is a second protocol that this computer speaks only while an invitation is
open.

### What someone has with a stolen part

| They have | They can |
| --- | --- |
| This computer's ID or address | Finish a handshake and be refused. They learn that it runs a link, and iroh may tell a caller its other network addresses while looking for a direct path. That happens in iroh before cagents refuses the caller, who can also have this computer send a few small packets to addresses the caller names. While an invitation is open they can tell that it is. |
| An unused invitation | Ask to pair, once, within five minutes. See [Pairing](#pairing). |
| A paired computer's endpoint key alone | Reach this computer's SSH server as if it were on the same network. sshd still wants a key. They can try passwords if your sshd accepts them. |
| A paired computer's SSH key alone | Nothing: sshd takes it only from this computer itself, where tunnels end. Someone already running programs here could use it. |
| Both, as from a stolen laptop or malware on it | Sign in here as you until you remove that computer. |
| This computer's endpoint key | Pretend to be this computer. A paired computer connects to them, then SSH stops on the wrong host key before it signs in. |

Each link has keys of its own, so removing one leaves the others as they were. No
private key is ever sent to the other computer.

**Programs running as you are not kept out.** They can read these keys and use an
open tunnel, as they can your own SSH keys. That includes agents, unless their
sandbox denies it. The commands above refuse agents, which prevents mistakes and
not a program that means harm.

### Pairing

An invitation holds this computer's ID, its addresses and a 128-bit secret, which
is spent when first presented whatever comes of it. Someone who reads it first can
ask to pair in your place. Someone who can change it can have you pair with
their computer instead, or stand between the two.

The code is what stops that. It is drawn from both IDs, the SSH key to be let in,
and a random number from each side. The side that dials commits to its number
before it learns the other's, so whoever is in the middle gets one try at a code
with a million values rather than searching for a match. Nothing is saved, and no
key let in, until you have answered on both computers. Answer only if you can see
both codes.

The side that dials keeps the addresses and relays it is sent after the codes were
compared, not those in the invitation. The other side lets it in only once it has
saved everything, so ending `cagents remote-access invite` before then leaves
nothing behind.

A name that another computer gives itself is shown and saved as letters, digits
and a few marks such as `-` and `'`. Its key must be a single Ed25519 key. Its host
keys, account name and relays are checked before anything uses them.

### Removing a computer

`cagents remote-access remove` takes the computer off the list, tells the running
service, and removes its line from `authorized_keys`, in that order. The service ends
its connections before the command returns. If the service could not be told, or
`access.json` was edited by hand, it notices within a few seconds. Turning
off remote access or the `computer_links` setting does the same for every
computer.

What the computer did before that stays done. Agents, terminals and other programs
it started here keep running, and a key it added to `authorized_keys` itself, or a
program it left, would let it back in. After a theft, check those too.

A lost computer cannot be told to forget its keys, and does not need to be.

### What a relay sees

The IDs and IP addresses of both computers, when they are connected, and how much
they send. It cannot read or change what they send, or pretend to be either. It
can drop it. A relay is used only if you name one, and none is contacted
otherwise. Its name is looked up with the DNS servers your system uses, and no
others. Nothing is published to a discovery service.

### What the SSH server sees

Connections from this computer itself. Rules by address, such as `Match Address`,
`PerSourcePenalties` and fail2ban, cannot tell paired computers apart, and a rule
that trusts connections from localhost trusts them. The key's line in
`authorized_keys` allows a terminal and refuses agent, port and X11 forwarding.
That limits accidents, not a person with a shell.

### Being overwhelmed

At most 32 handshakes are under way at once, and from the ninth on a caller has to
show it receives packets at its address. Further ones are ignored, so someone who
starts a few connections a second and finishes none can keep your computers from
connecting while it lasts. They cannot end a connection that is open. An unlisted
caller is logged at most once in ten seconds.
