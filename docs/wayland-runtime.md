# Container Wayland runtime

The Compose runtime uses headed Chromium on an unprivileged headless Sway compositor
(1920x1080, Xwayland disabled, wlroots pixman renderer, no host input devices). The
runtime supervises Wayland and wayvnc; wayvnc exposes unauthenticated RFB only on
`/run/job-applier-viewer/rfb.sock`. That directory is a private named volume mounted
only into `runtime` and `web`, both running as UID/GID 10001. The web service serves
the noVNC assets and forwards RFB bytes through its authenticated viewer WebSocket,
continuing to apply the existing Access identity, origin, viewer lifetime, takeover
lease, and RFB input filter checks. Caddy keeps the existing forward-auth gate and
routes `/browser/*` to web without stripping the path. No VNC or WebSocket listener
is published by the runtime.

`JOB_APPLIER_DISPLAY_BACKEND=wayland` is the Compose default. The runtime healthcheck
completes an RFB handshake with the shared socket; the web service's loopback-only
internal health endpoint verifies the noVNC HTML/JS assets and configured socket path.
Neither probe bypasses the authentication middleware or Caddy gate. End-to-end viewer
access through Caddy must be verified with an authenticated browser session (for example,
a HAR check). The web upstream accepts only Wayland's private Unix socket.

X11 is intentionally disabled: selecting `JOB_APPLIER_DISPLAY_BACKEND=x11` fails
runtime startup until websockify's upstream is private to the authenticated viewer
relay. The prior websockify listener was reachable by peers on the shared Compose
network, bypassing relay session-expiry, takeover, and input checks. Do not re-enable
X11 or mount the viewer socket volume into other services or publish its RFB transport.

## Isolated preview evidence

A disposable, network-isolated Bookworm container confirmed `wayvnc 0.5.0-1`
provides `-u/--unix-socket`. The socket offered RFB security type 1 (None), completed
the RFB handshake, and advertised 1920x1080. Unprivileged Sway started with
`WLR_BACKENDS=headless`, `WLR_RENDERER=pixman`, `WLR_LIBINPUT_NO_DEVICES=1`, and
`xwayland disable`. Chromium started with `--ozone-platform=wayland`; its Wayland
backend log reported a 1920x1080 display. The built application image was then run in
network-isolated disposable containers with a neutral page, temporary profile and
database, and a private shared viewer volume. BrowserAutomator selected Ozone Wayland;
Chromium reported a 1920x1080 screen and a 1920x1080 outer window with browser chrome
visible (1888x951 page viewport). A WebSocket RFB client completed passwordless
handshake, input without a lease was dropped, and click/scroll input after an operator
lease changed the neutral page. Clipboard transfer was not exercised. This preview
does not certify performance on production profiles or real application sites.
