#include "../include/trout_rt.h"
int main(void) {
#ifdef HELLO
    trout_rt_print_str("hello");
#endif
    return 0;
}
