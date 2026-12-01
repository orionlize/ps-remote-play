// SPDX-License-Identifier: AGPL-3.0-only
// ps-streaming: see testhooks.h.
#include "testhooks.h"

#include <stdatomic.h>

static atomic_bool uplink_cut;
static atomic_uint_least32_t fake_loss;

void ps_test_set_uplink_cut(bool cut) { atomic_store(&uplink_cut, cut); }
bool ps_test_uplink_cut(void) { return atomic_load(&uplink_cut); }

void ps_test_set_fake_loss(uint32_t permille)
{
	atomic_store(&fake_loss, permille > 1000 ? 1000 : permille);
}
uint32_t ps_test_fake_loss(void) { return atomic_load(&fake_loss); }
