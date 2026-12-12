#!/bin/sh
# audiopi post-build: root's SSH key, sshd locked to keys.
set -eu

DEVICE_DIR="${BR2_EXTERNAL_AUDIOPI_PATH}/../device"

if [ -f "${DEVICE_DIR}/authorized_keys" ]; then
	install -D -m 600 "${DEVICE_DIR}/authorized_keys" "${TARGET_DIR}/root/.ssh/authorized_keys"
	chmod 700 "${TARGET_DIR}/root/.ssh"
else
	echo "post-build: no device/authorized_keys, root will not be reachable over SSH" >&2
fi

if [ -f "${DEVICE_DIR}/wpa_supplicant.conf" ]; then
	install -D -m 600 "${DEVICE_DIR}/wpa_supplicant.conf" "${TARGET_DIR}/etc/wpa_supplicant.conf"
else
	rm -f "${TARGET_DIR}/etc/wpa_supplicant.conf"
fi

SSHD_CONFIG="${TARGET_DIR}/etc/ssh/sshd_config"
if [ -f "${SSHD_CONFIG}" ]; then
	sed -i -e 's/^#\?PermitRootLogin .*/PermitRootLogin prohibit-password/' \
	       -e 's/^#\?PasswordAuthentication .*/PasswordAuthentication no/' "${SSHD_CONFIG}"
fi
