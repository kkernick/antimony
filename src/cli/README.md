# CLI

Antimony’s command line is broken up into distinct sub-commands that you invoke immediately after the executable (e.g `antimony integrate`). Each of these sub-commands exist as a discrete file in this directory. 

Additionally, each sub-command implements a `run` method, which the main binary (`src/bin/antimony.rs`) dispatches to via a match on the `Command` enum. 