#!/bin/sh
# Reload udev rules and refresh desktop/icon caches (best effort).
if [ -x /sbin/udevadm ]; then
  /sbin/udevadm control --reload >/dev/null 2>&1 || true
  /sbin/udevadm trigger --subsystem-match=usb >/dev/null 2>&1 || true
fi
if [ -x /usr/bin/update-desktop-database ]; then
  /usr/bin/update-desktop-database -q usr/share/applications >/dev/null 2>&1
fi
if [ -x /usr/bin/gtk-update-icon-cache ]; then
  /usr/bin/gtk-update-icon-cache -q -t -f usr/share/icons/hicolor >/dev/null 2>&1
fi
exit 0
