#include <windows.h>

#define CHECK(cond, code)                                                      \
  do {                                                                         \
    if (!(cond))                                                               \
      ExitProcess(code);                                                       \
  } while (0)

void entry(void) {
  HANDLE heap;
  void *p, *q;
  SIZE_T sz;

  // 1. Получение кучи процесса
  heap = GetProcessHeap();
  CHECK(heap != NULL, 1);
  // The CRT takes its heap from PEB->ProcessHeap: it must be the same handle.
  CHECK(*(HANDLE *)(__readgsqword(0x60) + 0x30) == heap, 90);

  // 2. HeapAlloc: выделить 64 байта
  p = HeapAlloc(heap, 0, 64);
  CHECK(p != NULL, 2);

  // 3. HeapSize: проверить размер
  sz = HeapSize(heap, 0, p);
  CHECK(sz >= 64, 3);

  // 4. Записать что-то в память (проверка доступности)
  *(char *)p = 0x41; // 'A'
  CHECK(*(char *)p == 0x41, 4);

  // 5. HeapReAlloc: увеличить до 128 байт
  q = HeapReAlloc(heap, 0, p, 128);
  CHECK(q != NULL, 5);
  // Проверить, что данные сохранились (если переместилось – ок)
  CHECK(*(char *)q == 0x41, 6);

  // 6. HeapSize после ReAlloc
  sz = HeapSize(heap, 0, q);
  CHECK(sz >= 128, 7);

  // 7. HeapFree: освободить
  CHECK(HeapFree(heap, 0, q) != 0, 8);

  // 8. Попытаться освободить уже освобождённый блок – должно вернуть FALSE
  //    и установить ERROR_INVALID_HANDLE (но на самом деле поведение может быть
  //    разным, для простоты проверяем, что возвращает FALSE)
  SetLastError(0);
  BOOL result = HeapFree(heap, 0, q);
  CHECK(result == 0, 9);
  CHECK(GetLastError() != 0, 10);

  // 9. HeapAlloc with dwBytes==0 still returns a valid pointer (process heap /
  //    Microsoft Learn practical behaviour; freeable like any other block).
  p = HeapAlloc(heap, 0, 0);
  CHECK(p != NULL, 11);
  CHECK(HeapFree(heap, 0, p) != 0, 12);

  // 10. HeapReAlloc with dwBytes==0 frees the block and returns NULL.
  q = HeapAlloc(heap, 0, 64);
  CHECK(q != NULL, 13);
  p = HeapReAlloc(heap, 0, q, 0);
  CHECK(p == NULL, 14);

  // 11. HEAP_ZERO_MEMORY clears the payload.
  p = HeapAlloc(heap, HEAP_ZERO_MEMORY, 32);
  CHECK(p != NULL, 15);
  CHECK(*(volatile unsigned char *)p == 0, 16);
  CHECK(*((volatile unsigned char *)p + 31) == 0, 17);
  CHECK(HeapFree(heap, 0, p) != 0, 18);

  // 12. HEAP_ZERO_MEMORY must clear a *recycled* block. Step 11 only proves it
  //     for a fresh bump block, which is demand-zero anyway; the zeroing path
  //     is the free-list pop, so dirty a block, free it, and take it back.
  p = HeapAlloc(heap, 0, 32);
  CHECK(p != NULL, 19);
  for (int i = 0; i < 32; i++) {
    ((volatile unsigned char *)p)[i] = 0xAA;
  }
  CHECK(HeapFree(heap, 0, p) != 0, 20);
  q = HeapAlloc(heap, HEAP_ZERO_MEMORY, 32);
  CHECK(q != NULL, 21);
  CHECK(*(volatile unsigned char *)q == 0, 22);
  CHECK(*((volatile unsigned char *)q + 31) == 0, 23);
  CHECK(HeapFree(heap, 0, q) != 0, 24);

  ExitProcess(0);
}
