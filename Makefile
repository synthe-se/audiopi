# audiopi: Raspberry Pi 1 Model B rev 2 + HiFiBerry Amp2, a Buildroot system.
#
# One Docker builder image; Buildroot's source, its output tree and ccache live in named
# volumes (a bind mount on macOS is far too slow for a Buildroot output); source tarballs
# are cached in build/dl. The image lands in build_output/.
#
#   make help                     list targets
#   make all                      builder + aird + sdcard.img
#   make flash DISK=disk4         write build_output/sdcard.img to /dev/disk4 (asks first)
#   make deploy                   aird onto the running Pi, restarted (no reflash)

BR_VERSION ?= 2026.11

BUILDER_IMAGE ?= audiopi-builder
BR_VOLUME     ?= audiopi-buildroot
OUT_VOLUME    ?= audiopi-output
CCACHE_VOLUME ?= audiopi-ccache
# cargo's registry and aird's target directory, kept between builds
CARGO_VOLUME  ?= audiopi-cargo
TARGET_VOLUME ?= audiopi-aird-target

RUST_TARGET := arm-unknown-linux-musleabihf
AIRD_BIN     = $(OUT)/aird/aird

OUT := build_output
DL  := build/dl

# The Pi for SSH: aird publishes audiopi.local over mDNS (or an address, an ssh alias)
DEVICE ?= audiopi.local
SSH    := ssh -o ServerAliveInterval=5 -o ServerAliveCountMax=3 root@$(DEVICE)

BR_SRC   := /br/buildroot-$(BR_VERSION)
BR_MAKE  := make -C $(BR_SRC) O=/out BR2_EXTERNAL=/work/br2-external

DOCKER_RUN = docker run --rm \
	-v "$(CURDIR)":/work \
	-v "$(CURDIR)/$(DL)":/dl \
	-v $(BR_VOLUME):/br \
	-v $(OUT_VOLUME):/out \
	-v $(CCACHE_VOLUME):/ccache \
	-v $(CARGO_VOLUME):/opt/cargo/registry \
	-v $(TARGET_VOLUME):/cargo-target \
	-e BR2_DL_DIR=/dl \
	-e CARGO_TARGET_DIR=/cargo-target \
	-w /work \
	$(BUILDER_IMAGE)
DOCKER_RUN_IT = $(subst docker run --rm,docker run --rm -it,$(DOCKER_RUN))

.PHONY: help all builder buildroot defconfig aird check onde onde-install image menuconfig linux-menuconfig \
        savedefconfig shell flash deploy connect log clean distclean

.DEFAULT_GOAL := help

help: ## Show this help
	@grep -E '^[a-zA-Z_-]+:.*?## ' $(MAKEFILE_LIST) | \
		awk 'BEGIN {FS = ":.*?## "}; {printf "  \033[36m%-18s\033[0m %s\n", $$1, $$2}'

all: image ## Builder image + Buildroot + sdcard.img

builder: ## Build the Docker builder image
	docker build -t $(BUILDER_IMAGE) -f docker/Dockerfile.builder docker

$(DL) $(OUT):
	mkdir -p $@

buildroot: builder | $(DL) ## Unpack Buildroot $(BR_VERSION) into its volume
	@test -f $(DL)/buildroot-$(BR_VERSION).tar.xz || \
		curl -fL -o $(DL)/buildroot-$(BR_VERSION).tar.xz \
			https://buildroot.org/downloads/buildroot-$(BR_VERSION).tar.xz
	$(DOCKER_RUN) sh -c 'test -d $(BR_SRC) || tar -C /br -xf /dl/buildroot-$(BR_VERSION).tar.xz'

defconfig: buildroot ## Load br2-external/configs/audiopi_defconfig
	$(DOCKER_RUN) $(BR_MAKE) audiopi_defconfig

aird: builder | $(OUT) ## Build aird for the Pi -> build_output/aird/aird
	$(DOCKER_RUN) cargo build --release --locked -p aird --target $(RUST_TARGET)
	@mkdir -p $(OUT)/aird
	$(DOCKER_RUN) cp /cargo-target/$(RUST_TARGET)/release/aird /work/$(AIRD_BIN)
	@ls -lh $(AIRD_BIN)

check: builder ## Rust workspace: formatting, clippy (host and Pi), tests
	$(DOCKER_RUN) sh -c 'cargo fmt --all --check && \
		cargo clippy --locked --workspace --all-targets && \
		cargo clippy --locked --workspace --all-targets --target $(RUST_TARGET) && \
		cargo test --locked --workspace'

# Onde: airsend's engine for Android (BoltFFI: jniLibs + Kotlin bindings), then the APK.
ANDROID_NDK_HOME ?= $(HOME)/Library/Android/sdk/ndk/30.0.16248370
onde: ## Build Onde, the Android app -> onde/app/build/outputs/apk/debug/
	cd crates/airsend-ffi && ANDROID_NDK_HOME=$(ANDROID_NDK_HOME) boltffi pack android --release
	cd onde && ./gradlew assembleDebug

onde-install: onde ## Install Onde through adb (SERIAL= picks a device among several)
	adb $(if $(SERIAL),-s $(SERIAL)) install -r onde/app/build/outputs/apk/debug/app-debug.apk

image: defconfig aird ## Build everything -> build_output/sdcard.img
	$(DOCKER_RUN) sh -c '$(BR_MAKE) aird-rebuild all && cp /out/images/sdcard.img /work/$(OUT)/'
	@ls -lh $(OUT)/sdcard.img

menuconfig: buildroot ## Buildroot menuconfig (then: make savedefconfig)
	$(DOCKER_RUN_IT) $(BR_MAKE) menuconfig

linux-menuconfig: buildroot ## Kernel menuconfig
	$(DOCKER_RUN_IT) $(BR_MAKE) linux-menuconfig

savedefconfig: ## Save the current config back to audiopi_defconfig
	$(DOCKER_RUN) $(BR_MAKE) savedefconfig BR2_DEFCONFIG=/work/br2-external/configs/audiopi_defconfig

shell: ## A shell in the builder, Buildroot's tree at /br, its output at /out
	$(DOCKER_RUN_IT) bash

# macOS: refuse anything but an external disk, show it, ask, then write the raw device.
flash: ## Write sdcard.img to an SD card: make flash DISK=disk4
	@test -n "$(DISK)" || { echo "usage: make flash DISK=diskN  (see: diskutil list external)"; exit 1; }
	@test -f $(OUT)/sdcard.img || { echo "no $(OUT)/sdcard.img, run make image"; exit 1; }
	@diskutil info /dev/$(DISK) | grep -Eq 'Device Location: +External|Removable Media: +Removable' || \
		{ echo "/dev/$(DISK) is not an external disk, refusing"; exit 1; }
	@diskutil list /dev/$(DISK)
	@printf 'Erase /dev/$(DISK) and write $(OUT)/sdcard.img? [y/N] '; read a; [ "$$a" = y ]
	diskutil unmountDisk /dev/$(DISK)
	sudo dd if=$(OUT)/sdcard.img of=/dev/r$(DISK) bs=4m
	sync
	diskutil eject /dev/$(DISK)

deploy: aird ## Copy aird to the Pi ($(DEVICE)) and restart it
	scp -q $(AIRD_BIN) root@$(DEVICE):/usr/bin/aird.new
	$(SSH) 'mv /usr/bin/aird.new /usr/bin/aird && /etc/init.d/S60aird restart'

connect: ## SSH into the Pi ($(DEVICE))
	$(SSH)

log: ## Follow aird's log on the Pi
	$(SSH) 'tail -F /var/log/aird.log'

clean: ## Remove build_output/
	rm -rf $(OUT)

distclean: clean ## Also drop the Buildroot, output and ccache volumes
	-docker volume rm $(BR_VOLUME) $(OUT_VOLUME) $(CCACHE_VOLUME) $(CARGO_VOLUME) $(TARGET_VOLUME)
