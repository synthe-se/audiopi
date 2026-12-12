################################################################################
#
# aird
#
################################################################################

# cargo builds it (make aird: Buildroot's cargo infrastructure cannot vendor a local
# crate); this installs the static binary it left in build_output/aird/.
AIRD_VERSION = local
AIRD_SITE = $(BR2_EXTERNAL_AUDIOPI_PATH)/../build_output/aird
AIRD_SITE_METHOD = local
AIRD_LICENSE = MIT

define AIRD_INSTALL_TARGET_CMDS
	$(INSTALL) -D -m 0755 $(@D)/aird $(TARGET_DIR)/usr/bin/aird
endef

define AIRD_INSTALL_INIT_SYSV
	$(INSTALL) -D -m 0755 $(AIRD_PKGDIR)/S60aird $(TARGET_DIR)/etc/init.d/S60aird
	$(INSTALL) -D -m 0644 $(AIRD_PKGDIR)/aird.default $(TARGET_DIR)/etc/default/aird
endef

$(eval $(generic-package))
