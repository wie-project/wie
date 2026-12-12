// tls_hello: a Chromium-shaped TLS handshake probe for the Winsock lane
// (crates/wie-winapi/src/ws2_32.rs). Reproduces exactly the socket sequence
// net/socket/tcp_socket_win.cc drives:
//
//   getaddrinfo -> socket -> ioctlsocket(FIONBIO) -> WSAEventSelect(FD_CONNECT)
//   -> connect (WSAEWOULDBLOCK) -> wait event -> WSAEnumNetworkEvents
//   -> send ClientHello -> recv (WSAEWOULDBLOCK or data) with FD_READ waking it
//
// Chromium's TCPSocketDefaultWin::ReadIfReady does a one-time
// WSAEventSelect(FD_READ|FD_CLOSE) and then plain recv(), expecting the
// WSAEventSelect non-blocking side effect; the read event wakes the next recv.
// This micro fails loudly when that contract is broken instead of blocking.
//
// Pass = the peer answers with a TLS record whose message is a ServerHello.
// Exit codes name the failed step: 0 pass, 10..19 setup, 20..29 connect,
// 30..39 send, 40..49 read, 50 protocol mismatch.

#include <winsock2.h>
#include <ws2tcpip.h>
#include <windows.h>
#include <stdio.h>
#include <string.h>

/* ── ClientHello builder (TLS 1.2 record, SNI example.com) ──────────────── */

static unsigned char ch_buf[512];
static unsigned int ch_len;

static void put8(unsigned int v) { ch_buf[ch_len++] = (unsigned char)v; }
static void put16(unsigned int v) {
  put8((v >> 8) & 0xff);
  put8(v & 0xff);
}
static void put24(unsigned int v) {
  put8((v >> 16) & 0xff);
  put8((v >> 8) & 0xff);
  put8(v & 0xff);
}

/* extension: type + body */
static void ext_begin(unsigned int type, unsigned int body_len) {
  put16(type);
  put16(body_len);
}

static void build_client_hello(void) {
  static const unsigned char random[32] = {
      0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b,
      0x0c, 0x0d, 0x0e, 0x0f, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16,
      0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e, 0x1f, 0x20};
  static const char sni[] = "example.com";
  const unsigned int sni_len = sizeof(sni) - 1;
  /* server_name list: list_len + name_type + name_len + name */
  const unsigned int sni_list_len = 2 + 1 + 2 + sni_len;

  ch_len = 0;
  /* Record header: handshake, TLS 1.0 legacy version, length filled later. */
  put8(0x16);
  put8(0x03);
  put8(0x01);
  put16(0); /* record length, patched below */

  /* Handshake header: ClientHello, length filled below. */
  put8(0x01);
  put24(0);

  put16(0x0303); /* client_version TLS 1.2 */
  memcpy(ch_buf + ch_len, random, 32);
  ch_len += 32;
  put8(0); /* legacy_session_id empty */
  /* cipher suites: ECDHE-RSA-AES128-GCM, ECDHE-RSA-AES256-GCM, AES128-SHA */
  put16(6);
  put16(0xC02F);
  put16(0xC030);
  put16(0x002F);
  put8(1);
  put8(0); /* compression: null */

  /* extensions: server_name 20 + supported_groups 12 + ec_point_formats 6 +
     signature_algorithms 16. Pure TLS 1.2 (no supported_versions): offering
     TLS 1.3 without a key_share makes servers fail with NO_SHARED_CIPHER. */
  put16(20 + 12 + 6 + 16);
  {
    /* server_name */
    ext_begin(0x0000, sni_list_len);
    put16(sni_list_len - 2);
    put8(0); /* host_name */
    put16(sni_len);
    memcpy(ch_buf + ch_len, sni, sni_len);
    ch_len += sni_len;
    /* supported_groups: x25519, secp256r1, secp384r1 */
    ext_begin(0x000a, 8);
    put16(6);
    put16(0x001d);
    put16(0x0017);
    put16(0x0018);
    /* ec_point_formats: uncompressed */
    ext_begin(0x000b, 2);
    put8(1);
    put8(0);
    /* signature_algorithms: ecdsa_secp256r1_sha256, rsa_pss_rsae_sha256,
       rsa_pkcs1_sha256, rsa_pkcs1_sha384, rsa_pkcs1_sha512 */
    ext_begin(0x000d, 12);
    put16(10);
    put16(0x0403);
    put16(0x0804);
    put16(0x0401);
    put16(0x0501);
    put16(0x0601);
  }

  /* Patch the two lengths: handshake body excludes its own 4-byte header,
     the record length excludes only the 5-byte record header. */
  {
    unsigned int hs_body = ch_len - 9;          /* 5 record + 4 handshake */
    unsigned int rec_body = ch_len - 5;
    ch_buf[6] = (unsigned char)((hs_body >> 16) & 0xff);
    ch_buf[7] = (unsigned char)((hs_body >> 8) & 0xff);
    ch_buf[8] = (unsigned char)(hs_body & 0xff);
    ch_buf[3] = (unsigned char)((rec_body >> 8) & 0xff);
    ch_buf[4] = (unsigned char)(rec_body & 0xff);
  }
}

/* ── failure reporting ──────────────────────────────────────────────────── */

static int exit_code = 0;

static void fail(int code, const char *what) {
  printf("FAIL(%d): %s\n", code, what);
  exit_code = code;
}

/* ── Chromium-shaped steps ──────────────────────────────────────────────── */

static int phase2(void);

static void dump(const char *tag, const unsigned char *p, unsigned int n) {
  printf("%s (%u bytes):", tag, n);
  unsigned int i;
  for (i = 0; i < n && i < 48; i++)
    printf(" %02x", p[i]);
  if (n > 48)
    printf(" ...");
  printf("\n");
}

static SOCKET sock = INVALID_SOCKET;
static WSAEVENT ev = NULL;

/* One recv in the ReadIfReady shape: plain recv(); on WSAEWOULDBLOCK wait for
 * the FD_READ event (WSAEnumNetworkEvents) and retry, like DidSignalRead. */
static int chromium_read(unsigned char *buf, unsigned int cap, unsigned int *got) {
  unsigned int spins = 0;
  *got = 0;
  for (;;) {
    int rv = recv(sock, (char *)buf, (int)cap, 0);
    if (rv > 0) {
      *got = (unsigned int)rv;
      return 0;
    }
    if (rv == 0) {
      fail(41, "recv returned 0 (EOF) during handshake");
      return -1;
    }
    int err = WSAGetLastError();
    if (err != WSAEWOULDBLOCK) {
      printf("recv error: %d\n", err);
      fail(42, "recv failed with a non-WOULDBLOCK error");
      return -1;
    }
    /* WSAEWOULDBLOCK: wait for FD_READ, as DidSignalRead does. */
    if (++spins > 200) {
      fail(43, "200 WSAEWOULDBLOCK spins with no FD_READ event");
      return -1;
    }
    DWORD w = WaitForSingleObject(ev, 100);
    if (w == WSA_WAIT_TIMEOUT) {
      printf("spin %u: no FD_READ within 100 ms\n", spins);
      continue;
    }
    WSANETWORKEVENTS ne;
    memset(&ne, 0, sizeof(ne));
    if (WSAEnumNetworkEvents(sock, ev, &ne) == SOCKET_ERROR) {
      printf("WSAEnumNetworkEvents error: %d\n", WSAGetLastError());
      fail(44, "WSAEnumNetworkEvents failed");
      return -1;
    }
    printf("network events: lNetworkEvents=0x%x err0=%ld err4=%ld\n",
           (unsigned)ne.lNetworkEvents, (long)ne.iErrorCode[0],
           (long)ne.iErrorCode[4]);
  }
}

int main(void) {
  WSADATA wsa;
  if (WSAStartup(MAKEWORD(2, 2), &wsa) != 0) {
    fail(10, "WSAStartup");
    return exit_code;
  }
  build_client_hello();
  printf("ClientHello built: %u bytes\n", ch_len);
  dump("ClientHello", ch_buf, ch_len);

  /* getaddrinfo("example.com", "443") with AF_UNSPEC hints, like Chromium. */
  struct addrinfo hints, *res = NULL;
  memset(&hints, 0, sizeof(hints));
  hints.ai_family = AF_UNSPEC;
  hints.ai_socktype = SOCK_STREAM;
  hints.ai_protocol = IPPROTO_TCP;
  int gr = getaddrinfo("example.com", "443", &hints, &res);
  if (gr != 0) {
    printf("getaddrinfo error: %d\n", gr);
    fail(11, "getaddrinfo");
    return exit_code;
  }

  /* First AF_INET result (Chromium sorts, the exact order is not the point). */
  struct addrinfo *ai = res;
  while (ai && ai->ai_family != AF_INET)
    ai = ai->ai_next;
  if (!ai)
    ai = res;
  {
    char host[64] = {0};
    DWORD hostlen = sizeof(host);
    if (WSAAddressToStringA(ai->ai_addr, (DWORD)ai->ai_addrlen, NULL, host,
                            &hostlen) == 0)
      printf("connecting to %s\n", host);
  }

  sock = socket(ai->ai_family, ai->ai_socktype, ai->ai_protocol);
  if (sock == INVALID_SOCKET) {
    printf("socket error: %d\n", WSAGetLastError());
    fail(12, "socket");
    return exit_code;
  }

  /* Open(): SetNonBlockingAndGetError -> FIONBIO. */
  u_long one = 1;
  if (ioctlsocket(sock, FIONBIO, &one) == SOCKET_ERROR) {
    printf("ioctlsocket error: %d\n", WSAGetLastError());
    fail(13, "ioctlsocket FIONBIO");
    return exit_code;
  }

  /* DoConnect(): WSAEventSelect(FD_CONNECT) first, then connect. */
  ev = WSACreateEvent();
  if (ev == NULL) {
    printf("WSACreateEvent error: %d\n", WSAGetLastError());
    fail(14, "WSACreateEvent");
    return exit_code;
  }
  if (WSAEventSelect(sock, ev, FD_CONNECT) == SOCKET_ERROR) {
    printf("WSAEventSelect error: %d\n", WSAGetLastError());
    fail(15, "WSAEventSelect FD_CONNECT");
    return exit_code;
  }
  int cr = connect(sock, ai->ai_addr, (int)ai->ai_addrlen);
  int ce = WSAGetLastError();
  if (cr == 0) {
    /* MSDN: a non-blocking connect never returns 0; Chromium CHECKs this. */
    fail(20, "non-blocking connect returned 0");
    return exit_code;
  }
  if (ce != WSAEWOULDBLOCK) {
    printf("connect error: %d\n", ce);
    fail(21, "connect did not report WSAEWOULDBLOCK");
    return exit_code;
  }
  printf("connect: WSAEWOULDBLOCK (as expected)\n");

  DWORD w = WaitForSingleObject(ev, 10000);
  if (w != WAIT_OBJECT_0) {
    printf("WaitForSingleObject: 0x%lx\n", (unsigned long)w);
    fail(22, "FD_CONNECT event never signalled");
    return exit_code;
  }
  WSANETWORKEVENTS ne;
  memset(&ne, 0, sizeof(ne));
  if (WSAEnumNetworkEvents(sock, ev, &ne) == SOCKET_ERROR) {
    printf("WSAEnumNetworkEvents error: %d\n", WSAGetLastError());
    fail(23, "WSAEnumNetworkEvents after connect");
    return exit_code;
  }
  printf("connect events: lNetworkEvents=0x%x FD_CONNECT err=%ld\n",
         (unsigned)ne.lNetworkEvents, (long)ne.iErrorCode[4]);
  if (!(ne.lNetworkEvents & FD_CONNECT) || ne.iErrorCode[4] != 0) {
    fail(24, "FD_CONNECT missing or failed");
    return exit_code;
  }

  /* TCPSocketWin::ConnectCompleted also reads getsockopt(SO_ERROR). */
  {
    int so_err = -1;
    int optlen = (int)sizeof(so_err);
    if (getsockopt(sock, SOL_SOCKET, SO_ERROR, (char *)&so_err, &optlen) != 0) {
      printf("getsockopt(SO_ERROR) error: %d\n", WSAGetLastError());
      fail(25, "getsockopt(SO_ERROR) after connect");
      return exit_code;
    }
    if (so_err != 0) {
      printf("SO_ERROR after connect: %d\n", so_err);
      fail(26, "SO_ERROR pending after FD_CONNECT success");
      return exit_code;
    }
  }

  /* ReadIfReady(): one-time WSAEventSelect(FD_READ | FD_CLOSE). */
  if (WSAEventSelect(sock, ev, FD_READ | FD_CLOSE) == SOCKET_ERROR) {
    printf("WSAEventSelect(FD_READ) error: %d\n", WSAGetLastError());
    fail(16, "WSAEventSelect FD_READ|FD_CLOSE");
    return exit_code;
  }

  /* SSLClientSocketImpl: send the ClientHello. */
  int sent = send(sock, (const char *)ch_buf, (int)ch_len, 0);
  if (sent != (int)ch_len) {
    printf("send returned %d, expected %u, error %d\n", sent, ch_len,
           sent < 0 ? WSAGetLastError() : 0);
    fail(30, "send did not move the whole ClientHello");
    return exit_code;
  }
  printf("send: %d bytes\n", sent);

  /* Read the ServerHello: full TLS record header + first record. */
  unsigned char hdr[5];
  unsigned int got = 0;
  if (chromium_read(hdr, 5, &got) != 0)
    return exit_code;
  if (got != 5) {
    fail(45, "short record header");
    return exit_code;
  }
  dump("record header", hdr, 5);
  if (hdr[0] != 0x16) {
    printf("record type 0x%02x (0x16 = handshake, 0x15 = alert)\n", hdr[0]);
    /* An alert is still proof the transport delivered the peer's bytes. */
    if (hdr[0] == 0x15) {
      fail(50, "peer sent a TLS alert record");
      return exit_code;
    }
    fail(51, "first record is not a handshake");
    return exit_code;
  }
  unsigned int reclen = ((unsigned int)hdr[3] << 8) | hdr[4];
  printf("handshake record: %u bytes\n", reclen);

  unsigned char body[16384];
  unsigned int have = 0;
  while (have < reclen) {
    unsigned int chunk = 0;
    if (chromium_read(body + have, reclen - have, &chunk) != 0)
      return exit_code;
    have += chunk;
  }
  printf("handshake body: %u bytes, msg type 0x%02x\n", have, body[0]);
  if (body[0] == 0x02) {
    printf("PASS: ServerHello received\n");
  } else {
    dump("handshake body", body, have);
    fail(52, "handshake body is not a ServerHello");
    return exit_code;
  }

  /* IsConnected()/IsConnectedAndIdle() shape: recv(MSG_PEEK, 1). The byte it
   * reports must still be there for the next recv — a consuming peek corrupts
   * the TLS stream (drops one byte of the next record). */
  {
    unsigned char pk = 0, nx = 0;
    int pr = recv(sock, (char *)&pk, 1, MSG_PEEK);
    if (pr == 0) {
      fail(60, "recv(MSG_PEEK) returned 0 (EOF) mid-handshake");
      return exit_code;
    }
    if (pr == SOCKET_ERROR) {
      int e = WSAGetLastError();
      printf("recv(MSG_PEEK) error: %d\n", e);
      if (e != WSAEWOULDBLOCK) {
        fail(61, "recv(MSG_PEEK) failed");
        return exit_code;
      }
      printf("peek: WSAEWOULDBLOCK (nothing queued)\n");
    } else {
      printf("peek: 0x%02x\n", pk);
      int nr = recv(sock, (char *)&nx, 1, 0);
      if (nr != 1) {
        fail(62, "recv after peek failed");
        return exit_code;
      }
      if (nx != pk) {
        printf("peek 0x%02x but next byte 0x%02x — MSG_PEEK consumed data\n",
               pk, nx);
        fail(63, "recv(MSG_PEEK) consumed the byte");
        return exit_code;
      }
    }
  }

  closesocket(sock);
  WSACloseEvent(ev);

  /* ── phase 2: overlapped WSASend/WSARecv (TCPSocketWin::Write shape) ────── */
  /* Chromium's Write uses overlapped WSASend and only accepts the completion
   * as synchronous when the OVERLAPPED's hEvent came back signalled
   * (ResetEventIfSignaled); otherwise it watches the event forever. */
  if (phase2() != 0)
    return exit_code;

  freeaddrinfo(res);
  WSACleanup();
  return 0;
}

/* Connect example.com:80 in the Chromium shape and drive one overlapped
 * WSASend + one overlapped WSARecv through it. Returns 0 on pass. */
static int phase2(void) {
  struct addrinfo hints, *res = NULL;
  memset(&hints, 0, sizeof(hints));
  hints.ai_family = AF_INET;
  hints.ai_socktype = SOCK_STREAM;
  hints.ai_protocol = IPPROTO_TCP;
  if (getaddrinfo("example.com", "80", &hints, &res) != 0 || !res) {
    fail(70, "phase2 getaddrinfo");
    return -1;
  }
  SOCKET s = socket(res->ai_family, res->ai_socktype, res->ai_protocol);
  if (s == INVALID_SOCKET) {
    fail(71, "phase2 socket");
    return -1;
  }
  u_long one = 1;
  ioctlsocket(s, FIONBIO, &one);
  WSAEVENT sev = WSACreateEvent();
  WSAEventSelect(s, sev, FD_CONNECT);
  if (connect(s, res->ai_addr, (int)res->ai_addrlen) != SOCKET_ERROR ||
      WSAGetLastError() != WSAEWOULDBLOCK) {
    fail(72, "phase2 connect");
    return -1;
  }
  if (WaitForSingleObject(sev, 10000) != WAIT_OBJECT_0) {
    fail(73, "phase2 FD_CONNECT");
    return -1;
  }
  WSANETWORKEVENTS ne;
  memset(&ne, 0, sizeof(ne));
  WSAEnumNetworkEvents(s, sev, &ne);
  if (!(ne.lNetworkEvents & FD_CONNECT) || ne.iErrorCode[4] != 0) {
    fail(74, "phase2 FD_CONNECT outcome");
    return -1;
  }
  printf("phase2: connected\n");

  /* Overlapped WSASend of an HTTP request. */
  static const char req[] =
      "GET / HTTP/1.1\r\nHost: example.com\r\nConnection: close\r\n\r\n";
  WSABUF wb;
  wb.len = (ULONG)(sizeof(req) - 1);
  wb.buf = (char *)req;
  OVERLAPPED ov;
  memset(&ov, 0, sizeof(ov));
  ov.hEvent = WSACreateEvent();
  DWORD num = 0;
  int rv = WSASend(s, &wb, 1, &num, 0, &ov, NULL);
  if (rv == 0) {
    printf("phase2: WSASend completed synchronously, %lu bytes\n", num);
    /* A synchronous overlapped completion leaves hEvent signalled and the
     * OVERLAPPED filled in — that is what ResetEventIfSignaled tests. */
    if (WaitForSingleObject(ov.hEvent, 0) != WAIT_OBJECT_0) {
      fail(75, "synchronous WSASend left hEvent unsignalled");
      return -1;
    }
    if (ov.Internal != 0 || ov.InternalHigh != num) {
      printf("OVERLAPPED.Internal=%llx InternalHigh=%llx (num=%lu)\n",
             (unsigned long long)ov.Internal,
             (unsigned long long)ov.InternalHigh, num);
      fail(76, "synchronous WSASend left the OVERLAPPED unfilled");
      return -1;
    }
  } else {
    int e = WSAGetLastError();
    if (e != WSA_IO_PENDING) {
      printf("phase2 WSASend error: %d\n", e);
      fail(77, "WSASend failed");
      return -1;
    }
    if (WaitForSingleObject(ov.hEvent, 10000) != WAIT_OBJECT_0) {
      fail(78, "WSASend completion event never signalled");
      return -1;
    }
    DWORD wflags = 0;
    if (!WSAGetOverlappedResult(s, &ov, &num, FALSE, &wflags) ||
        num != wb.len) {
      fail(79, "WSAGetOverlappedResult after WSASend");
      return -1;
    }
  }
  printf("phase2: request sent (%lu bytes), hEvent signalled\n", num);

  /* Overlapped WSARecv of the response: success must carry bytes and signal
   * hEvent; SOCKET_ERROR must be WSA_IO_PENDING, never a bare WSAEWOULDBLOCK
   * on an overlapped socket. */
  char resp[4096];
  WSABUF rb;
  rb.len = sizeof(resp);
  rb.buf = resp;
  OVERLAPPED rov;
  memset(&rov, 0, sizeof(rov));
  rov.hEvent = WSACreateEvent();
  DWORD rnum = 0, rflags = 0;
  rv = WSARecv(s, &rb, 1, &rnum, &rflags, &rov, NULL);
  if (rv == 0) {
    printf("phase2: WSARecv completed synchronously, %lu bytes\n", rnum);
    if (rnum == 0) {
      fail(80, "WSARecv reported 0 bytes on a live connection");
      return -1;
    }
    if (WaitForSingleObject(rov.hEvent, 0) != WAIT_OBJECT_0) {
      fail(81, "synchronous WSARecv left hEvent unsignalled");
      return -1;
    }
  } else {
    int e = WSAGetLastError();
    printf("phase2: WSARecv pending, error %d\n", e);
    if (e != WSA_IO_PENDING) {
      fail(82, "WSARecv failed with a non-IO_PENDING error");
      return -1;
    }
    if (WaitForSingleObject(rov.hEvent, 10000) != WAIT_OBJECT_0) {
      fail(83, "WSARecv completion event never signalled");
      return -1;
    }
    if (!WSAGetOverlappedResult(s, &rov, &rnum, FALSE, &rflags) || rnum == 0) {
      fail(84, "WSAGetOverlappedResult after WSARecv");
      return -1;
    }
  }
  printf("phase2: response first byte 0x%02x ('%c')\n",
         (unsigned char)resp[0], resp[0]);
  if (resp[0] != 'H') {
    fail(85, "response is not HTTP");
    return -1;
  }

  closesocket(s);
  WSACloseEvent(sev);
  WSACloseEvent(ov.hEvent);
  WSACloseEvent(rov.hEvent);
  freeaddrinfo(res);
  printf("PASS: phase2 overlapped write/read\n");
  return 0;
}
