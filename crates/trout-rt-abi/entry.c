/* The compiler selects the entry object matching the Trout main signature. */
#include <stdint.h>
#ifdef TROUT_UNIT_MAIN
extern void trout_main(void);
int main(void) { trout_main(); return 0; }
#else
extern int64_t trout_main(void);
int main(void) { return (uint8_t)trout_main(); }
#endif
