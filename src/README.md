# Antimony Source

This folder contains the Antimony Source Tree, which contains the core logic of the `antimony` executable, organized into the following folders:

* `bin`: Contains the binary targets, including the main `antimony` executable and its helper utilities.
* `cli`: Contains the definitions for the command line parsing.
* `fab`: Contains fabricators, which compose parts of the sandbox, and are cached together.
* `setup`: Contains the core logic for setting up the sandbox environment.
* `shared`: Contains shared functionality between the various sub-folders. Chiefly among these is the `profile` sub-folder, which contains the core definitions and logic of the Profile.

