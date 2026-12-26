## WDM 2.6.3

**Please update.** This release fixes a bug that could delete the wrong file. The app and the browser extension are both **2.6.3**. Install over any 2.x version: your download list, settings and saved cookies carry over unchanged.

### Fixed
- **Deleting a download could delete an older file of the same name.** If a folder already held `report.pdf` and you removed a new, unfinished `report.pdf` download with "Also delete the downloaded file" ticked, WDM deleted the old file for good. It now deletes only files that belong to that download.
- **YouTube videos** can be downloaded from the window and the browser, not only with the command line.
- **A video with the same title as a file you already have** is saved as `name (1).mp4`; the older file is never touched. While it downloads you will see a temporary `.wdm-video-…` folder.
- **Site grabber:** very large or endless pages no longer fill the memory.
- **Exit** lets running downloads save their progress first.

### Security
- Other Windows users on the same PC can no longer open the connection between the browser and WDM or pose as WDM to receive download requests, which can hold login cookies.

### Known limits
- Builds are not code-signed, so Windows SmartScreen may warn about an unknown publisher.
