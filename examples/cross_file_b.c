/* cross_callee is deliberately written on one line, and that line has the same
 * number as the call site in cross_file_a.c, so stepping between the two files
 * changes the file but not the line number. */



int cross_callee(int x) { return x + 1; }
