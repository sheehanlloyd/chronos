CC = gcc
CFLAGS = -g -O0 -fno-omit-frame-pointer -mbranch-protection=none -Wall
BUILD_DIR = build

SRCS := $(filter-out multi_cu_a.c multi_cu_b.c,$(wildcard *.c))
BINS := $(patsubst %.c,$(BUILD_DIR)/%,$(SRCS))

.PHONY: all clean

all: $(BUILD_DIR) $(BINS) $(BUILD_DIR)/hello_nopie $(BUILD_DIR)/multi_cu

$(BUILD_DIR):
	mkdir -p $(BUILD_DIR)

$(BUILD_DIR)/%: %.c | $(BUILD_DIR)
	$(CC) $(CFLAGS) -o $@ $<

$(BUILD_DIR)/hello_nopie: hello.c | $(BUILD_DIR)
	$(CC) $(CFLAGS) -no-pie -o $@ $<

$(BUILD_DIR)/multi_cu: multi_cu_a.c multi_cu_b.c | $(BUILD_DIR)
	$(CC) $(CFLAGS) -o $@ multi_cu_a.c multi_cu_b.c

clean:
	rm -rf $(BUILD_DIR)
