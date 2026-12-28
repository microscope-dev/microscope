/* SPDX-License-Identifier: MIT OR Apache-2.0 */
#ifndef MICROSCOPE_VIEWS_H
#define MICROSCOPE_VIEWS_H

#ifdef __APPLE__
#define MICROSCOPE_VIEWS_SECTION_BEGIN ".section __TEXT,__uscope_views,regular,no_dead_strip\n"
#define MICROSCOPE_VIEWS_SECTION_END   ".text\n"
#else
#define MICROSCOPE_VIEWS_SECTION_BEGIN ".pushsection .debug_microscope_views,\"\",@progbits\n"
#define MICROSCOPE_VIEWS_SECTION_END   ".popsection\n"
#endif

#define MICROSCOPE_VIEWS_FILE(path)                                        \
    __asm__(MICROSCOPE_VIEWS_SECTION_BEGIN                                 \
            ".byte 1, 1\n"                                                 \
            ".long 8f - 7f\n"                                              \
            "7:\n"                                                         \
            ".incbin \"" path "\"\n"                                       \
            "8:\n"                                                         \
            MICROSCOPE_VIEWS_SECTION_END)

#define MICROSCOPE_KERNEL(name, source, module)                            \
    __asm__(MICROSCOPE_VIEWS_SECTION_BEGIN                                 \
            ".byte 2, 1\n"                                                 \
            ".long 8f - 7f\n"                                              \
            "7:\n"                                                         \
            ".short 4f - 3f\n"                                             \
            "3:\n"                                                         \
            ".ascii \"" name "\"\n"                                        \
            "4:\n"                                                         \
            ".long 6f - 5f\n"                                              \
            "5:\n"                                                         \
            ".incbin \"" source "\"\n"                                     \
            "6:\n"                                                         \
            ".incbin \"" module "\"\n"                                     \
            "8:\n"                                                         \
            MICROSCOPE_VIEWS_SECTION_END)

#define MICROSCOPE_VISUALIZER(name, path)                                  \
    __asm__(MICROSCOPE_VIEWS_SECTION_BEGIN                                 \
            ".byte 3, 1\n"                                                 \
            ".long 8f - 7f\n"                                              \
            "7:\n"                                                         \
            ".short 4f - 3f\n"                                             \
            "3:\n"                                                         \
            ".ascii \"" name "\"\n"                                        \
            "4:\n"                                                         \
            ".incbin \"" path "\"\n"                                       \
            "8:\n"                                                         \
            MICROSCOPE_VIEWS_SECTION_END)

#endif
