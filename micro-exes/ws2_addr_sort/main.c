/* ws2_addr_sort: WSAIoctl(SIO_ADDRESS_LIST_SORT) in place, as Chromium's DNS
 * address sorter calls it. Must succeed and keep every address in the list.
 * Exit 0 = pass. */
#include <winsock2.h>
#include <ws2tcpip.h>
#include <stdio.h>
#include <string.h>

int main(void) {
    WSADATA wsa;
    if (WSAStartup(MAKEWORD(2, 2), &wsa) != 0) return 1;
    SOCKET s = socket(AF_INET6, SOCK_STREAM, IPPROTO_TCP);
    if (s == INVALID_SOCKET) return 2;

    struct sockaddr_in6 a[2];
    memset(a, 0, sizeof a);
    a[0].sin6_family = AF_INET6;
    a[0].sin6_addr.s6_addr[15] = 1; /* ::1 */
    a[1].sin6_family = AF_INET6;
    a[1].sin6_addr.s6_addr[10] = 0xff; /* ::ffff:127.0.0.1 */
    a[1].sin6_addr.s6_addr[11] = 0xff;
    a[1].sin6_addr.s6_addr[12] = 127;
    a[1].sin6_addr.s6_addr[15] = 1;

    DWORD len = sizeof(SOCKET_ADDRESS_LIST) + sizeof(SOCKET_ADDRESS);
    SOCKET_ADDRESS_LIST *list = (SOCKET_ADDRESS_LIST *)calloc(1, len);
    list->iAddressCount = 2;
    for (int i = 0; i < 2; i++) {
        list->Address[i].lpSockaddr = (struct sockaddr *)&a[i];
        list->Address[i].iSockaddrLength = sizeof a[i];
    }
    DWORD returned = 0;
    if (WSAIoctl(s, SIO_ADDRESS_LIST_SORT, list, len, list, len, &returned, NULL, NULL) != 0) {
        printf("ws2_addr_sort: WSAIoctl failed %d\n", WSAGetLastError());
        return 3;
    }
    if (list->iAddressCount != 2) return 4;
    int seen = 0;
    for (int i = 0; i < 2; i++) {
        if (list->Address[i].lpSockaddr == (struct sockaddr *)&a[0]) seen |= 1;
        if (list->Address[i].lpSockaddr == (struct sockaddr *)&a[1]) seen |= 2;
    }
    if (seen != 3) return 5;
    closesocket(s);
    WSACleanup();
    printf("ws2_addr_sort ok\n");
    return 0;
}
