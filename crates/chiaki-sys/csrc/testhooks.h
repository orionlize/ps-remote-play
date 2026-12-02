// SPDX-License-Identifier: AGPL-3.0-only
// ps-streaming: switches for M0 experiments against a real console
// (`probe m0`). Process-wide and off unless set; nothing else touches them.
#ifndef PS_TESTHOOKS_H
#define PS_TESTHOOKS_H

#include <stdbool.h>
#include <stdint.h>

// An uplink cut: every Takion (UDP) packet we would send is dropped, and the
// ctrl (TCP) channel holds its messages until the cut ends, as TCP would
// through an outage. What the console sends still comes in.
void ps_test_set_uplink_cut(bool cut);
bool ps_test_uplink_cut(void);

// Congestion reports claim this share of packets lost, in permille (0: the
// real figures). Overrides the packet_loss_max clamp.
void ps_test_set_fake_loss(uint32_t permille);
uint32_t ps_test_fake_loss(void);

// What the LaunchSpec asks for as afkTimeout and afkTimeoutDisconnect
// (chiaki-ng's fixed 100 unless set). Read when a session starts.
void ps_test_set_afk_timeouts(uint32_t afk, uint32_t afk_disconnect);
uint32_t ps_test_afk_timeout(void);
uint32_t ps_test_afk_timeout_disconnect(void);

#endif
