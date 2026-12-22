include $(TOPDIR)/rules.mk

PKG_NAME:=inetspeed-rs
PKG_VERSION:=0.1.0
PKG_RELEASE:=1

PKG_MAINTAINER:=NeolnaX
PKG_LICENSE:=MIT
PKG_LICENSE_FILES:=LICENSE

include $(INCLUDE_DIR)/package.mk

define Package/inetspeed-rs
  SECTION:=net
  CATEGORY:=Network
  TITLE:=Pure-Rust multi-connection & multi-WAN speedtest CLI
  URL:=https://github.com/NeolnaX/inetspeed-rs
endef

define Package/inetspeed-rs/description
  Lightweight pure-Rust multi-connection speedtest CLI with per-thread
  independent TCP sockets, isolated Bufferbloat latency probing, and
  SO_BINDTODEVICE multi-WAN benchmarking.
endef

ifeq ($(ARCH),aarch64)
  RUST_TARGET:=aarch64-unknown-linux-musl
else ifeq ($(ARCH),x86_64)
  RUST_TARGET:=x86_64-unknown-linux-musl
else ifeq ($(ARCH),arm)
  RUST_TARGET:=armv7-unknown-linux-musleabihf
else
  RUST_TARGET:=$(ARCH)-unknown-linux-musl
endif

define Build/Prepare
	mkdir -p $(PKG_BUILD_DIR)
	$(CP) $(CURDIR)/../../Cargo.toml $(PKG_BUILD_DIR)/
	$(CP) $(CURDIR)/../../src $(PKG_BUILD_DIR)/
endef

define Build/Compile
	cd $(PKG_BUILD_DIR) && \
	CC_$(shell echo $(RUST_TARGET) | tr '-' '_')="$(TARGET_CC)" \
	AR_$(shell echo $(RUST_TARGET) | tr '-' '_')="$(TARGET_AR)" \
	CARGO_TARGET_$(shell echo $(RUST_TARGET) | tr 'a-z-' 'A-Z_')_LINKER="$(TARGET_CC)" \
	cargo build --release --target $(RUST_TARGET)
endef

define Package/inetspeed-rs/install
	$(INSTALL_DIR) $(1)/usr/bin
	$(INSTALL_BIN) $(PKG_BUILD_DIR)/target/$(RUST_TARGET)/release/inetspeed $(1)/usr/bin/inetspeed
endef

$(eval $(call BuildPackage,inetspeed-rs))
