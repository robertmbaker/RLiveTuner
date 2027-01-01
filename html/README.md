# RLiveTuner homepage

Serve this folder as a static site, keeping `index.html`, `style.css` and `assets/` together. No build step or application executable is needed. The site links directly to the public GitHub release for the Windows x64 MSI, release notes and SHA-256 checksums. No installer files are hosted here.

For each release, update the version, installer size, signing status, download URLs and PowerShell example in `index.html` together. Verify the MSI against the checksum file from the same tag before deploying.

The demo video is not in git because of its size (17 MB). Before you deploy, put it at `assets/rlivetuner-demo.mp4`. Without it, the page shows the poster image, but the video will not play. The video loads only when a visitor presses play. The server should support HTTP range requests so visitors can skip through the video.

The [vehicle photograph by Alexander Rivera](https://unsplash.com/photos/yFSogTdWX9I) is used under the [Unsplash License](https://unsplash.com/license). Keep the credit in the footer. The pictured WRX is illustrative. Bench testing covers A2TB000N (2008 Legacy 2.5 GT Limited), A2UI001L (2007 Legacy GT spec.B) and A2UG002T (2007 Liberty GT, Australia).

The webfonts have their own SIL Open Font License notices for [IBM Plex Mono](assets/ibm-plex-mono.txt), [Manrope](assets/manrope.txt) and [Space Grotesk](assets/space-grotesk.txt). Preserve these alongside the fonts. The photograph and fonts retain their respective terms. The independent project has no Subaru endorsement.
