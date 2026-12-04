MINGW_CC := x86_64-w64-mingw32-gcc
MINGW_STRIP := x86_64-w64-mingw32-strip
CFLAGS := -O2 -shared -nostdlib -fno-builtin -fno-stack-protector -Wall -Wextra -e DllMain

all: out/ucrtbase.dll

out/ucrtbase.dll: ucrtbase.c
	@mkdir -p out
	$(MINGW_CC) $(CFLAGS) $< -lkernel32 -o $@
	$(MINGW_STRIP) --strip-unneeded $@

clean:
	rm -rf out

.PHONY: all clean
