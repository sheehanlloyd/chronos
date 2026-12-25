#include <pthread.h>
#include <stdio.h>

/* Starts a second thread between main and the final printf. Chronos supports
 * single-threaded targets only, so recording this program must be rejected
 * where the thread is created. */

static void *worker(void *arg) {
    *(int *)arg = 1;
    return NULL;
}

int main(void) {
    int done = 0;
    pthread_t thread;
    pthread_create(&thread, NULL, worker, &done);
    pthread_join(thread, NULL);
    printf("done = %d\n", done);
    return 0;
}
