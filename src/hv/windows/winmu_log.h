/* SPDX-License-Identifier: MIT */
#ifndef HV_WINDOWS_WINMU_LOG_H
#define HV_WINDOWS_WINMU_LOG_H

#include "../../types.h"

/*
 * ESP Stage 2 winmu boot log (ESP_STAGE2 Windows builds): Aura's console and the guest's UART
 * bytes are kept in two RAM rings from Stage 2's start. Before a reboot that ends a boot which
 * never entered the guest, and at every guest start, they are written into the existing file aura-winmu-last.log at the
 * root of the Aurora ESP, in place (rust_esp_overwrite_log()). Once the guest has run, its own
 * storage driver owns ANS and nothing is written to the disk: USB0's console has the log then.
 */
#define WINMU_LOG_FILE "aura-winmu-last.log"

void winmu_log_host(const void *buf, size_t len);
void winmu_log_guest_putc(u8 c);
/* The winmu= ESP partition: saving is possible from now on. */
void winmu_log_arm(const char *esp_uuid);
/* The guest is about to run: from here on nothing is written to the disk. */
void winmu_log_guest_entered(void);
/* Write the log to the ESP if this boot may (armed, guest never entered). 0 when written. */
int winmu_log_save(const char *why);
/*
 * The guest-start boundary, after the hypervisor's set-up and before guest RAM is placed: write
 * the log on every boot (NVMe started again from Mu's WAKE state, then handed on to Mu again).
 * 0 when written, -1 when not written (the boot goes on), -2 when ANS could not be handed on to
 * Mu again (the boot must not go on).
 */
int winmu_log_save_at_guest_start(void);

#endif
