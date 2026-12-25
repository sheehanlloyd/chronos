#include <signal.h>
#include <stdio.h>

/* Raises a signal to itself between main and the final printf. Chronos does
 * not record signal delivery, so recording this program must be rejected at
 * the point where the signal would be delivered. */

static volatile sig_atomic_t seen = 0;

static void on_usr1(int sig) {
    (void)sig;
    seen = 1;
}

int main(void) {
    signal(SIGUSR1, on_usr1);
    raise(SIGUSR1);
    printf("seen = %d\n", (int)seen);
    return 0;
}
