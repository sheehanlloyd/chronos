/* Never reaches a stop location and never exits: a target for testing the
 * recording step budget, deadline and cancellation. */

int main(void) {
    volatile unsigned long turns = 1;
    while (turns) {
        turns += 2;
    }
    return 0;
}
