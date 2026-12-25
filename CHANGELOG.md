# Changelog

User-visible and operationally material changes. Generate entries from the agreed release process
rather than editing several version sources by hand. Format: [Keep a Changelog](https://keepachangelog.com), [SemVer](https://semver.org).

## [Unreleased]

### Changed

- The game renders at 640×400 instead of 320×200, at the same frame time in the benchmark. It uses
  about 31 MB more memory for the smaller texture copies.

### Fixed

- Textures stay clean when they are far away or seen at an angle, and wall edges are smooth.
- Lamps are attached to the wall from every angle: the plate lies on the wall, the arm sticks out of
  it and the lantern hangs at its end.
- Maps are random again: every load and every `M` press used to give the same map.
- Walls hide the lamps behind them, and lamps hang on the side of the wall they face.
- Lamps are drawn whole. The atlas holds three frames, but it was cut into eight strips.
- The player no longer gets stuck or boxed in after a new map, and small or huge map sizes no
  longer crash the renderer.
- The bottom row of walls and the horizon during a jump no longer show the top row of the texture.
- The game view keeps its shape and stays inside the window at every size.
- Arrow keys no longer scroll the page, a held key survives a tap on the opposite key, and walking
  mode ends when the game loses focus.
- The panel shows the real seed of the map and the real frame rate, and the minimap keeps its size
  after the panel is closed and opened.
