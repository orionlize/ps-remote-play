// SPDX-License-Identifier: AGPL-3.0-only
//
// Stand-ins for the chiaki-ng code that build.rs leaves out: PSN remote play
// (NAT hole punching, lib/src/remote/holepunch.c) and the AIA certificate
// helpers in lib/src/aia*.c.
//
// We reach the console directly over the LAN or Tailscale and never create a
// holepunch session, so session.c and ctrl.c only reach these behind
// `if(session->holepunch_session)` / `if(session->rudp)` checks that are false
// for us. The stubs return errors (or nothing useful) in case that assumption
// ever breaks. Every holepunch symbol the rest of lib/src references must be
// here, or binaries that use sessions fail to link.

#include <chiaki/common.h>
#include <netinet/in.h> // holepunch.h uses INET6_ADDRSTRLEN without including it
#include <chiaki/remote/holepunch.h>

#include <string.h>

// From lib/src/aia.h, which is not included here because it pulls in curl.
ChiakiErrorCode chiaki_aia_init(void);

ChiakiErrorCode chiaki_aia_init(void)
{
	return CHIAKI_ERR_SUCCESS;
}

CHIAKI_EXPORT ChiakiHolepunchRegistInfo chiaki_get_regist_info(ChiakiHolepunchSession session)
{
	(void)session;
	ChiakiHolepunchRegistInfo info;
	memset(&info, 0, sizeof(info));
	return info;
}

CHIAKI_EXPORT void chiaki_get_ps_selected_addr(ChiakiHolepunchSession session, char *ps_ip)
{
	(void)session;
	(void)ps_ip; // left as is: the caller already holds the console's address
}

CHIAKI_EXPORT uint16_t chiaki_get_ps_ctrl_port(ChiakiHolepunchSession session)
{
	(void)session;
	return 0;
}

CHIAKI_EXPORT chiaki_socket_t *chiaki_get_holepunch_sock(ChiakiHolepunchSession session, ChiakiHolepunchPortType type)
{
	(void)session;
	(void)type;
	return NULL;
}

CHIAKI_EXPORT ChiakiErrorCode holepunch_session_create_offer(ChiakiHolepunchSession session)
{
	(void)session;
	return CHIAKI_ERR_UNINITIALIZED;
}

CHIAKI_EXPORT ChiakiErrorCode chiaki_holepunch_session_punch_hole(ChiakiHolepunchSession session, ChiakiHolepunchPortType port_type)
{
	(void)session;
	(void)port_type;
	return CHIAKI_ERR_UNINITIALIZED;
}

CHIAKI_EXPORT void chiaki_holepunch_session_fini(ChiakiHolepunchSession session)
{
	(void)session;
}
