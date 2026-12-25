# C fixtures used by the tests, the README session, the program generator
# and the benchmark.
# CFLAGS below are the build flags Chronos supports for a target: debug info,
# no optimisation, frame pointers, no pointer authentication. Run on AArch64
# Linux; the tests expect the binaries in examples/build/.
CC = gcc
CFLAGS = -g -O0 -fno-omit-frame-pointer -mbranch-protection=none -Wall
BUILD_DIR = build

MULTI_FILE_SRCS := multi_cu_a.c multi_cu_b.c cross_file_a.c cross_file_b.c
SRCS := $(filter-out $(MULTI_FILE_SRCS),$(wildcard *.c))
BINS := $(patsubst %.c,$(BUILD_DIR)/%,$(SRCS))

.PHONY: all clean

all: $(BUILD_DIR) $(BINS) $(BUILD_DIR)/hello_nopie $(BUILD_DIR)/multi_cu $(BUILD_DIR)/cross_file $(BUILD_DIR)/same_name

$(BUILD_DIR):
	mkdir -p $(BUILD_DIR)

$(BUILD_DIR)/%: %.c | $(BUILD_DIR)
	$(CC) $(CFLAGS) -o $@ $<

# The one fixture that starts a thread.
$(BUILD_DIR)/thread_create: CFLAGS += -pthread

$(BUILD_DIR)/hello_nopie: hello.c | $(BUILD_DIR)
	$(CC) $(CFLAGS) -no-pie -o $@ $<

$(BUILD_DIR)/multi_cu: multi_cu_a.c multi_cu_b.c | $(BUILD_DIR)
	$(CC) $(CFLAGS) -o $@ multi_cu_a.c multi_cu_b.c

$(BUILD_DIR)/cross_file: cross_file_a.c cross_file_b.c | $(BUILD_DIR)
	$(CC) $(CFLAGS) -o $@ cross_file_a.c cross_file_b.c

SAME_NAME_SRCS := same_name/main.c same_name/left/part.c same_name/right/part.c
$(BUILD_DIR)/same_name: $(SAME_NAME_SRCS) | $(BUILD_DIR)
	$(CC) $(CFLAGS) -o $@ $(SAME_NAME_SRCS)

clean:
	rm -rf $(BUILD_DIR)
