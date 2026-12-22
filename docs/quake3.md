# Run Quake 3

This guide starts a Quake 3 Arena server through the agent and the dev broker.
It takes the place of an automated test, because CI has no Quake 3 game data.

## What you need

- A Quake 3 Arena licence and the game data of a patched install: `pak0.pk3` to `pak8.pk3` from its `baseq3` directory.
- A Linux box with Docker, x86-64 or arm64.
- A place inside your network that serves the nine files over HTTP or HTTPS.

`pak0.pk3` comes from the retail disc or a bought copy.
`pak1.pk3` to `pak8.pk3` come with the 1.32 point release.

## Why the game data is not in the image

Quake 3's game data is licensed.
The image `gspawn-quake3` holds ioquake3 from Debian 13 and nothing else.
The broker names each file in `spawn`, with a URL and a SHA-256.
The agent downloads it once, checks it, keeps it in its cache and mounts it read-only into the container.
So the files stay where the licence holder put them, and on the boxes that run their servers.

## The files

These are the checksums of the nine files.
Compare them with yours before you start: `sha256sum baseq3/pak*.pk3`.

| File | Bytes | SHA-256 |
| --- | --- | --- |
| `baseq3/pak0.pk3` | 479493658 | `7ce8b3910620cd50a09e4f1100f426e8c6180f68895d589f80e6bd95af54bcae` |
| `baseq3/pak1.pk3` | 374405 | `d4ffd60b4b414c3419499e321b6f5c2e933cf082df85823ad2d6ae2f803e1682` |
| `baseq3/pak2.pk3` | 7511182 | `ccae938a2f13a03b24902d675181d516a431699701ed88023a307f34b5bcd58c` |
| `baseq3/pak3.pk3` | 276305 | `d03c0a0e06b99f9ecca2be7389f57faed406e85f7c09b9c56afdfa53ba25e312` |
| `baseq3/pak4.pk3` | 9600350 | `af5f6d5c82fe4440ae0bb660f0648d1fa1731a9e8305a9eb652aa243428697f1` |
| `baseq3/pak5.pk3` | 191872 | `69f87070ca7719e252a3ba97e6483f6663939c987ede550d1268d4d9a07b45bc` |
| `baseq3/pak6.pk3` | 7346884 | `bb4f0ae2bf603b050fb665436d3178ce7c1c20360e67bacf7c14d93daff38daf` |
| `baseq3/pak7.pk3` | 320873 | `de6283ce23e3486a2622c5dbf73d3721a59f24debd380e90f43a97d952fea283` |
| `baseq3/pak8.pk3` | 454478 | `812c9e97f231e89cefede3848c6110b7bd34245093af6f22c2cacde3e6b15663` |

## Steps

1. Build the image on the box, from the repository root.

   ```sh
   docker build -t ghcr.io/no42-org/gspawn-quake3:1 images/quake3
   ```

2. Serve the files.
   Any web server works.
   This one serves the directory that holds `baseq3` to the box itself only.

   ```sh
   cd /path/to/quake3 && python3 -m http.server 8000 --bind 127.0.0.1
   ```

   A plain HTTP server on a LAN address shows the files to everyone on that LAN.
   Bind it to `127.0.0.1` when the agent runs on the same box, or use URLs that carry their own authorisation.

3. Start the dev broker, enroll the agent and run it, as the [README](../README.md#run-a-game-server) describes.
   Point `--games-dir` at the repository's `games` directory, which holds `quake3.toml`.

4. Write the server's config file.

   ```sh
   printf 'set sv_hostname "gspawn quake3"\nmap q3dm1\n' > /tmp/q3.cfg
   ```

5. Spawn the server at the broker prompt.
   The line is long, because it names all nine files.
   This shell loop prints it.

   ```sh
   cd /path/to/quake3
   printf 'spawn agent-1 quake3 /tmp/q3.cfg demo'
   for f in baseq3/pak?.pk3; do
     printf ' --file %s %s http://127.0.0.1:8000/%s' "$f" "$(sha256sum "$f" | cut -d' ' -f1)" "$f"
   done; echo
   ```

   The broker prints the reply with the server's ID, then one event per state: `fetching`, `starting`, `ready`.
   The first spawn downloads about 505 MB.
   Later spawns use the cache and open no URL.

6. Check the server.
   `s-...` is the server ID from the reply.

   ```text
   status agent-1 s-...
   cmd agent-1 s-... path
   ```

   `status` shows the map `q3dm1`.
   `path` lists the nine files under `/usr/lib/ioquake3/baseq3`.

7. Join with a Quake 3 client: `connect <box address>:27960`.

8. Stop the server.

   ```text
   stop agent-1 s-...
   ```

## A mod

A mod lives in its own game directory, such as `cpma` or `osp`.
The definition admits `.pk3` files only.
A mod that ships loose files, such as config directories, needs them packed into a `.pk3` of your own first.

Add each of the mod's files to the spawn, and pick the mod with the setting `fs_game`.

```text
spawn agent-1 quake3 /tmp/q3.cfg demo --file baseq3/pak0.pk3 ... --file cpma/z-cpma-pak150.pk3 <sha256> <url> --set fs_game cpma
```

`cmd agent-1 s-... path` then lists the mod's directory before `baseq3`.

`--set dedicated 2` announces the server to the engine's public master servers.
The default, `1`, does not.

## When it fails

| What you see | Why |
| --- | --- |
| The reply is the error `missing_file` | The spawn does not name one of the nine files. The message names it. |
| The reply is the error `file_not_allowed` | A path is not `<directory>/<name>.pk3`, or is named twice. |
| The reply is the error `setting_not_allowed` | The setting does not exist, or the value is not one word of letters, digits, `_`, `-` and `.`. |
| The server ends as `failed` with `fetch_failed` | A download did not answer with status 200, stalled for 60 seconds or passed 4 GiB. The message names the file. |
| The server ends as `failed` with `checksum_mismatch` | The file at the URL is not the one the checksum names. Nothing is kept. |
| The server ends as `failed` with `exited_before_ready` | The engine stopped before it answered. The event and `list` carry its last lines in `log_tail`. |

ioquake3 checks the game data itself and needs all nine files.
With `pak0.pk3` alone it stops with `Quake 3 data files are missing. Please copy "pak1.pk3" through "pak8.pk3"`.
That is why the definition requires all nine.

## What the server can write

The container's root file system is read-only, and so is every fetched file.
The engine writes below its server directory only, which is `/data` in the container.
ioquake3 refuses `writeconfig` for any extension but `.cfg`, and refuses a path that leaves its directory.
The command sets `vm_game 2`, so the engine runs the game code from the `.pk3` files and not from a native library.

## Tested

These steps ran on 2026-12-22 on a Debian 13.8 virtual machine, x86-64, with 2 cores and 2 GB of memory.
The engine was ioquake3 `1.36+u20250316.526edd3+dfsg-1` from Debian, with Docker 26.1.5.
The run used the console only: no client joined.

- The server reached `ready`, `status` showed `q3dm1`, and `path` listed all nine files.
- The server stayed `ready` across an agent restart, and `stop` ended it.
- A second spawn of the same `pak0.pk3` opened no URL.
- The agent's log at `trace` held no URL and no host of one.
- The cache held nine files with mode 0444, named by their checksums.
- A spawn with `pak0.pk3` only, against a test copy of the definition, ended as `failed` with the engine's message above.
- `writeconfig evil.so` and `writeconfig ../evil.cfg` were both refused by the engine.

A mod through `fs_game` was not part of this run.
