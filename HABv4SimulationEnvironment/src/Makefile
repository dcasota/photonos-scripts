# PhotonOS-HABv4Emulation-ISOCreator Makefile

CC = gcc
CFLAGS = -Wall -O2 -g -Wno-format-truncation -Wno-stringop-truncation
TARGET = PhotonOS-HABv4Emulation-ISOCreator

# Main sources
# Added modular components as they are refactored
SRCS = PhotonOS-HABv4Emulation-ISOCreator.c \
       rpm_secureboot_patcher.c \
       habv4_common.c \
       hab/iso/hab_iso.c
HDRS = rpm_secureboot_patcher.h habv4_common.h hab/iso/hab_iso.h

# Modular sources (for future migration)
# When ready to switch, replace SRCS with:
# SRCS_MODULAR = habv4_main.c habv4_common.c habv4_keys.c habv4_efuse.c \
#                habv4_drivers.c habv4_kernel.c habv4_iso.c habv4_diag.c \
#                rpm_secureboot_patcher.c
# HDRS_MODULAR = habv4_common.h rpm_secureboot_patcher.h

# Sub-projects
HAB_PRELOADER_DIR = hab/preloader
HAB_ISO_DIR = hab/iso

.PHONY: all clean install hab-preloader hab-iso test

all: $(TARGET)

$(TARGET): $(SRCS) $(HDRS)
	$(CC) $(CFLAGS) -o $@ $(SRCS)
	@echo "Built: $@ ($$(stat -c%s $@) bytes)"

# v1.9.88: kernel identity tests (rpm_vercmp, kernel package selection and
# the identity check emitted into the linux-mok / linux-esx-mok specs).
TEST_BIN = tests/test_kernel_identity

$(TEST_BIN): tests/test_kernel_identity.c rpm_secureboot_patcher.c rpm_secureboot_patcher.h
	$(CC) $(CFLAGS) -o $@ tests/test_kernel_identity.c rpm_secureboot_patcher.c

test: $(TEST_BIN)
	./$(TEST_BIN)
	bash tests/test_kernel_identity.sh ./$(TEST_BIN)

hab-preloader:
	@if [ -f $(HAB_PRELOADER_DIR)/Makefile ]; then \
		$(MAKE) -C $(HAB_PRELOADER_DIR); \
	fi

hab-iso:
	@if [ -f $(HAB_ISO_DIR)/Makefile ]; then \
		$(MAKE) -C $(HAB_ISO_DIR); \
	fi

clean:
	rm -f $(TARGET) $(TEST_BIN)
	@if [ -f $(HAB_PRELOADER_DIR)/Makefile ]; then \
		$(MAKE) -C $(HAB_PRELOADER_DIR) clean; \
	fi
	@if [ -f $(HAB_ISO_DIR)/Makefile ]; then \
		$(MAKE) -C $(HAB_ISO_DIR) clean; \
	fi

install: $(TARGET)
	install -m 755 $(TARGET) /usr/local/bin/
	@echo "Installed to /usr/local/bin/$(TARGET)"

help:
	@echo "Targets:"
	@echo "  all           - Build main tool and sub-projects"
	@echo "  clean         - Remove build artifacts"
	@echo "  install       - Install to /usr/local/bin"
	@echo "  hab-preloader - Build HAB PreLoader (requires efitools)"
	@echo "  hab-iso       - Build hab_iso tool"
