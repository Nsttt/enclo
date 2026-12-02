/*
 * libkrunfw.dll for libkrun on Windows.
 *
 * libkrunfw publishes no build for Windows, and its Windows kernel config
 * is older than the kernel enclo boots everywhere else. This library holds
 * that same kernel instead: the x86-64 guest kernel of libkrunfw 6.0.0,
 * whose bytes scripts/build-vmm.ps1 takes unchanged out of the project's
 * Linux library, behind the two functions libkrun calls. libkrun checks
 * the version before it reads the kernel.
 *
 * Built by clang, whose #embed puts kernel.bin into the library. The
 * kernel's load address, entry point and size come from the command line.
 */
#include <stddef.h>

#define ABI_VERSION 6

__attribute__((aligned(4096))) static char KERNEL_BUNDLE[] = {
#embed "kernel.bin"
};

_Static_assert(sizeof(KERNEL_BUNDLE) == KERNEL_SIZE,
               "kernel.bin is not the size it was given as");

__declspec(dllexport) char *krunfw_get_kernel(size_t *load_addr, size_t *entry_addr,
                                              size_t *size)
{
    *load_addr = KERNEL_LOAD;
    *entry_addr = KERNEL_ENTRY;
    *size = sizeof(KERNEL_BUNDLE);
    return &KERNEL_BUNDLE[0];
}

__declspec(dllexport) int krunfw_get_version(void)
{
    return ABI_VERSION;
}
