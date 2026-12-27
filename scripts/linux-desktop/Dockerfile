ARG RUST_IMAGE
FROM ${RUST_IMAGE}
ARG BUILD_PACKAGES
ARG DEBIAN_SNAPSHOT=20261118T000000Z
# snapshot.debian.org is slow and sometimes refuses connections: retry each
# download and the whole update/install sequence. Skip dpkg fsyncs, docs,
# man pages, translations and extra apt metadata in this ephemeral image.
RUN rm -f /etc/apt/sources.list.d/debian.sources \
    && printf 'force-unsafe-io\n' >/etc/dpkg/dpkg.cfg.d/broscribe-unsafe-io \
    && printf '%s\n' 'path-exclude=/usr/share/doc/*' 'path-exclude=/usr/share/man/*' \
       'path-exclude=/usr/share/locale/*' >/etc/dpkg/dpkg.cfg.d/broscribe-no-docs \
    && printf 'deb [check-valid-until=no] https://snapshot.debian.org/archive/debian/%s/ trixie main\n' "$DEBIAN_SNAPSHOT" > /etc/apt/sources.list \
    && printf '%s\n' \
       'Acquire::Retries "8";' \
       'Acquire::http::Timeout "60";' \
       'Acquire::https::Timeout "60";' \
       'Acquire::Languages "none";' \
       'Acquire::IndexTargets::deb::DEP-11::DefaultEnabled "false";' \
       'Acquire::IndexTargets::deb::CNF::DefaultEnabled "false";' \
       > /etc/apt/apt.conf.d/80retries \
    && for attempt in 1 2 3; do \
         apt-get update -qq \
         && DEBIAN_FRONTEND=noninteractive apt-get install -y -qq --no-install-recommends $BUILD_PACKAGES \
            xvfb x11-utils x11-xserver-utils xauth xdotool wmctrl dbus-x11 at-spi2-core python3-pyatspi python3-dbus python3-gi \
            xfce4-session xfce4-panel xfwm4 xfce4-settings xfce4-notifyd libxfce4ui-utils \
            xdg-desktop-portal xdg-desktop-portal-gtk gnome-keyring libsecret-tools \
            pipewire pipewire-pulse wireplumber libspa-0.2-modules pulseaudio-utils \
            mesa-vulkan-drivers libgl1-mesa-dri fonts-dejavu-core adwaita-icon-theme imagemagick procps jq \
            faketime \
         && break; \
         [ "$attempt" = 3 ] && exit 1; sleep 20; \
       done \
    && fontconfig_libdir="$(pkg-config --variable=libdir fontconfig 2>/dev/null || true)" \
    && for dir in /usr/lib/*-linux-gnu ${fontconfig_libdir:+"$fontconfig_libdir"}; do \
         if [ -d "$dir" ]; then \
           find "$dir" -newermt '@1577836800' -exec touch -h -d '@1577836800' {} +; \
           find -L "$dir" -newermt '@1577836800' -exec touch -d '@1577836800' {} + 2>/dev/null || true; \
         fi; \
       done \
    && test -e "/usr/lib/$(uname -m)-linux-gnu/faketime/libfaketime.so.1" \
    && rm -rf /var/lib/apt/lists/* \
    && useradd -m -u 1000 qa
USER qa
WORKDIR /home/qa
