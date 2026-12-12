/* udp_peek: MSG_PEEK on a UDP socket must not consume the datagram.
 * The socket binds on 127.0.0.1 port 0, sendto hands it one datagram, and
 * three reads follow: recvfrom(MSG_PEEK), a plain recvfrom — both must see
 * the full payload — then a non-blocking recv (ioctlsocket FIONBIO) with the
 * queue empty, which must fail with WSAEWOULDBLOCK rather than block.
 * Exit 0 = pass; each failing step exits with its own code. */
#include <winsock2.h>
#include <ws2tcpip.h>
#include <windows.h>
#include <stdio.h>
#include <string.h>

static int expect(const char *step, const char *buf, int len) {
    if (len != 5 || memcmp(buf, "hello", 5) != 0) {
        printf("udp_peek: %s got len %d\n", step, len);
        return 0;
    }
    return 1;
}

int main(void) {
    WSADATA wsa;
    if (WSAStartup(MAKEWORD(2, 2), &wsa) != 0) return 1;

    SOCKET s = socket(AF_INET, SOCK_DGRAM, IPPROTO_UDP);
    if (s == INVALID_SOCKET) return 2;

    struct sockaddr_in addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin_family = AF_INET;
    addr.sin_addr.s_addr = htonl(INADDR_LOOPBACK);
    addr.sin_port = 0;
    if (bind(s, (struct sockaddr *)&addr, sizeof(addr)) != 0) return 3;

    struct sockaddr_in bound;
    int boundlen = sizeof(bound);
    if (getsockname(s, (struct sockaddr *)&bound, &boundlen) != 0) return 4;

    SOCKET t = socket(AF_INET, SOCK_DGRAM, IPPROTO_UDP);
    if (t == INVALID_SOCKET) return 5;
    struct sockaddr_in to;
    memset(&to, 0, sizeof(to));
    to.sin_family = AF_INET;
    to.sin_addr.s_addr = bound.sin_addr.s_addr;
    to.sin_port = bound.sin_port;
    if (sendto(t, "hello", 5, 0, (struct sockaddr *)&to, sizeof(to)) != 5) return 6;

    char buf[64];
    struct sockaddr_in from;
    int fromlen = sizeof(from);
    int n = recvfrom(s, buf, sizeof(buf), MSG_PEEK, (struct sockaddr *)&from, &fromlen);
    if (n == SOCKET_ERROR) return 7;
    if (!expect("peek", buf, n)) return 8;

    fromlen = sizeof(from);
    n = recvfrom(s, buf, sizeof(buf), 0, (struct sockaddr *)&from, &fromlen);
    if (n == SOCKET_ERROR) return 9;
    if (!expect("recv", buf, n)) return 10;

    /* WSARecvFrom honours *lpFlags = MSG_PEEK the same way. */
    if (sendto(t, "hello", 5, 0, (struct sockaddr *)&to, sizeof(to)) != 5) return 13;
    WSABUF wb;
    wb.buf = buf;
    wb.len = sizeof(buf);
    DWORD got = 0, wflags = MSG_PEEK;
    fromlen = sizeof(from);
    if (WSARecvFrom(s, &wb, 1, &got, &wflags, (struct sockaddr *)&from, &fromlen, NULL, NULL) != 0)
        return 14;
    if (!expect("WSARecvFrom peek", buf, (int)got)) return 15;
    fromlen = sizeof(from);
    n = recvfrom(s, buf, sizeof(buf), 0, (struct sockaddr *)&from, &fromlen);
    if (!expect("recv after WSARecvFrom peek", buf, n)) return 16;

    /* Non-blocking, and still non-blocking after a select() readiness probe. */
    u_long one = 1;
    if (ioctlsocket(s, FIONBIO, &one) != 0) return 11;
    fd_set rd;
    FD_ZERO(&rd);
    FD_SET(s, &rd);
    struct timeval zero = {0, 0};
    if (select(0, &rd, NULL, NULL, &zero) == SOCKET_ERROR) return 17;
    n = recv(s, buf, sizeof(buf), 0);
    if (n != SOCKET_ERROR || WSAGetLastError() != WSAEWOULDBLOCK) return 12;

    closesocket(t);
    closesocket(s);
    WSACleanup();
    printf("udp_peek ok\n");
    return 0;
}
