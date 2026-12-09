# Chunksmith Bridge

A client mod for [Sunrise](https://sunrise.so) that draws distant terrain beyond your render
distance: the land a [Chunksmith](https://modrinth.com/mod/chunksmith) server hands out (made for
Distant Horizons and voxy), and the chunks you have visited yourself.

Sunrise no longer has far terrain of its own (since dev build 6ea98cd), so this mod meshes and
draws it with its own renderer.

## How it works

1. When you join a server, the mod says hello on Chunksmith's `chunksmith:lod` channel
   (protocol 4, Chunksmith 4.x and newer).
2. It asks for the LOD regions around you and downloads them, over Chunksmith's download port
   or, on servers without one, over the game connection. They are stored in
   `chunksmith-bridge/<server>/<dimension>/`.
3. From each region it builds a surface map (height, block and biome colours, trees, water) and
   draws it as blocks beyond the chunks the game has loaded. Right at the edge of your render
   distance the far land is drawn block by block, so near and far meet without a seam; further
   out the cells get larger.
4. **Visited chunks:** chunks you have been to are remembered as you last saw them and drawn
   the same way after you leave. This also works on servers without Chunksmith (not in
   singleplayer).
5. **Frontier's map:** with Frontier (the minimap and world map mod) installed, the far land
   (downloaded and visited) also shows on its minimap and world map wherever Frontier hasn't
   been yet. What you explored yourself always wins: only columns Frontier has never seen are
   filled. Without Frontier this part does nothing.

The block and biome colours come from the game you're playing, so new blocks and biomes (and
those a server adds) look right. Each region is downloaded once and kept. A region that was
downloaded while the server had generated only part of it is fetched again once the server's
copy has grown, so no ring of missing land stays around the area the server generated first.

Far terrain you have seen is kept: compressed copies of the built meshes stay in memory and in
`chunksmith-bridge/<server>/<dimension>/meshes/`, so after a rejoin or a new game it is back
within seconds instead of being built again.

`chunksmith-bridge/log.txt` tells you what's going on: `connected to Chunksmith`,
`fetching N far regions`, `N far regions stored`, and how much far terrain is drawn.

## Settings

Options → Mods → **Chunksmith Bridge**:

- **Far Terrain (chunks):** how far the far land is drawn (default 256 chunks = 4096 blocks).
- **Far Detail:** how fine the far land is, Lowest to Ultra.
- **Distant Detail:** how far out the land stays as detailed as near you (1/4x to 64x).
- **Block-by-Block Range:** how far past your render distance it matches the real blocks.
- **Vertex Limit:** the most far terrain kept on the graphics card (millions of vertices, default
  8). Over it the distance gets coarser on its own. Raise it slowly: integrated GPUs can hang
  with tens of millions.
- **World Fog:** on, the world's fog moves out to the far terrain's end; off, no fog and the far
  terrain fades out at its end.
- **Zoom Detail:** when you zoom (spyglass, zoom key) the land in view gets finer; *Every
  Block* draws the land at your crosshair block by block, however far away.
- **Remember Visited Chunks:** keep chunks you have been to (on by default).
- **Show on Frontier's Map:** put the far land on Frontier's minimap and world map (on by
  default; nothing happens without Frontier).

These are saved in `chunksmith-bridge/settings.txt` in the game folder, which also has:

```
radius=8192
chat=false
refresh=false
```

- `radius`: how far around you to download, in blocks (512 to 16384, default 8192). Every region
  of 512×512 blocks takes about 15 MB on disk: 8192 is up to ~12 GB, 16384 up to ~45 GB, if the
  server has that much. While the disk has less than 2 GB free, nothing more is downloaded
  (checked on Linux and macOS).
- `refresh`: `true` downloads a region again when the server's copy changed. By default every
  region is downloaded once and then kept.
- `chat`: `true` shows the mod's messages in the chat. They always go to
  `chunksmith-bridge/log.txt`.

## Network

- On joining any server, before it knows whether the server runs Chunksmith, the mod registers
  the `chunksmith:lod` channel (`minecraft:register`) and sends a hello on it: the protocol
  version, the formats it wants and the download radius from its settings. A server without
  Chunksmith ignores both, and the mod sends nothing more there.
- Downloads go over the game connection, or over plain HTTP to the address the server names in
  its answer (usually the same host, Chunksmith's download port; the server may name another
  host). That host sees your IP address, the dimension and regions asked for, and the download
  token the server issued.
- No other hosts, no data collected. The Frontier map export only writes Frontier's own map
  files on your computer (`sunrise-mod-data/frontier/maps/`) and its own
  `frontier-stamps.txt`.
- What the server sends is checked before it is used: a dimension name must be one the server
  offered and a plain folder name (`[a-z0-9_.-]`, not `.`/`..` or a Windows device name), so
  nothing is written outside `chunksmith-bridge/<server>/`; the download host and token may not
  hold control characters or spaces, so they can't add to the HTTP request; and in-band data is
  taken only for regions the mod asked for, up to 256 MB a region and 512 MB at once.

## Requirements

- For land you haven't visited: a server running Chunksmith with LOD data. On Paper the plugin
  only serves over its download port (game port + 1 by default), so that port must be
  reachable.
- Visited chunks need no server support.

## Limits

- Far terrain is a surface: no caves, small plants or transparent water far away.
- Shader packs may not match the far terrain's depth and lighting.
- The block and biome table is built once per game session: after switching to a server with
  other biomes or blocks, restart the game.
- Frontier shows a filled region when it loads it: one it already holds in memory shows after
  it lets go of it (two minutes unused) or the next time you join.

## Licence

GPL-3.0-only, like Chunksmith, whose wire and file formats this mod follows.
