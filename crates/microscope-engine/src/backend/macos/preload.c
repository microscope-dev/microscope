/*
 * Minimal macOS preload constructor embedded in `microscope` and injected via
 * `DYLD_INSERT_LIBRARIES` for launched targets.
 *
 * Before user dylib constructors or `main()` run, looks up the parent's
 * registered handoff receive port via `mach_ports_lookup(mach_task_self())`,
 * sends `mach_task_self()` + `pid` + `ppid` + a send-once reply port in a
 * 48-byte complex Mach message (MSG_ID_PRELOAD_HANDOFF = 0x4d530001), and
 * blocks until the parent replies with MSG_ID_PRELOAD_GO_AHEAD (0x4d530002)
 * or closes the send-once right.
 */

#include <mach/mach.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <sys/ptrace.h>
#include <unistd.h>

#define MICROSCOPE_MSG_ID_PRELOAD_HANDOFF 0x4d530001u
#define MICROSCOPE_MSG_ID_PRELOAD_GO_AHEAD_STOP 0x4d530003u

struct microscope_preload_handoff_msg {
    mach_msg_header_t header;
    mach_msg_body_t body;
    mach_msg_port_descriptor_t task_port;
    uint32_t pid;
    uint32_t ppid;
};

struct microscope_go_ahead_reply {
    mach_msg_header_t header;
    mach_msg_trailer_t trailer;
};

_Static_assert(sizeof(struct microscope_preload_handoff_msg) == 48,
               "handoff message size must match wire.rs");
_Static_assert(offsetof(struct microscope_preload_handoff_msg, pid) == 40,
               "handoff pid offset must match wire.rs");
_Static_assert(offsetof(struct microscope_preload_handoff_msg, ppid) == 44,
               "handoff ppid offset must match wire.rs");

static int should_self_trace(void) {
    const char *env = getenv("MICROSCOPE_PRELOAD_TRACE_PPID");
    if (env == NULL || *env == '\0') {
        return 0;
    }
    uint64_t val = 0;
    for (const char *p = env; *p != '\0'; ++p) {
        if (*p < '0' || *p > '9') {
            return 0;
        }
        val = val * 10u + (uint64_t)(*p - '0');
    }
    return val > 0 && (pid_t)val == getppid();
}

__attribute__((constructor, visibility("hidden")))
static void microscope_preload_handoff(void) {
    int trace_me = should_self_trace();
    if (trace_me) {
        (void)ptrace(PT_TRACE_ME, 0, (caddr_t)0, 0);
        (void)ptrace(PT_SIGEXC, 0, (caddr_t)0, 0);
    }

    mach_port_t self = mach_task_self();
    mach_port_array_t ports = NULL;
    mach_msg_type_number_t count = 0;

    if (mach_ports_lookup(self, &ports, &count) != KERN_SUCCESS ||
        ports == NULL || count == 0) {
        return;
    }

    mach_port_t parent_port = ports[0];
    vm_deallocate(self, (vm_address_t)ports,
                  (vm_size_t)(count * sizeof(mach_port_t)));

    if (!MACH_PORT_VALID(parent_port)) {
        return;
    }

    mach_port_t reply_port = MACH_PORT_NULL;
    if (mach_port_allocate(self, MACH_PORT_RIGHT_RECEIVE, &reply_port) !=
        KERN_SUCCESS) {
        mach_port_deallocate(self, parent_port);
        return;
    }

    struct microscope_preload_handoff_msg msg;
    msg.header.msgh_bits = MACH_MSGH_BITS_COMPLEX |
                           MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND,
                                          MACH_MSG_TYPE_MAKE_SEND_ONCE);
    msg.header.msgh_size = sizeof(msg);
    msg.header.msgh_remote_port = parent_port;
    msg.header.msgh_local_port = reply_port;
    msg.header.msgh_voucher_port = MACH_PORT_NULL;
    msg.header.msgh_id = (mach_msg_id_t)MICROSCOPE_MSG_ID_PRELOAD_HANDOFF;

    msg.body.msgh_descriptor_count = 1;
    msg.task_port.name = self;
    msg.task_port.pad1 = 0;
    msg.task_port.pad2 = 0;
    msg.task_port.disposition = MACH_MSG_TYPE_COPY_SEND;
    msg.task_port.type = MACH_MSG_PORT_DESCRIPTOR;

    msg.pid = (uint32_t)getpid();
    msg.ppid = (uint32_t)getppid();

    int stop_after = 0;
    kern_return_t kr = mach_msg(&msg.header, MACH_SEND_MSG, sizeof(msg), 0,
                                MACH_PORT_NULL, MACH_MSG_TIMEOUT_NONE,
                                MACH_PORT_NULL);
    if (kr == KERN_SUCCESS) {
        struct microscope_go_ahead_reply reply;
        if (mach_msg(&reply.header, MACH_RCV_MSG, 0, sizeof(reply),
                     reply_port, MACH_MSG_TIMEOUT_NONE, MACH_PORT_NULL) ==
            KERN_SUCCESS) {
            stop_after =
                ((uint32_t)reply.header.msgh_id ==
                 MICROSCOPE_MSG_ID_PRELOAD_GO_AHEAD_STOP);
        }
    }

    (void)mach_port_destruct(self, reply_port, 0, 0);
    (void)mach_port_deallocate(self, parent_port);

    if (trace_me && stop_after) {
        (void)kill(getpid(), SIGSTOP);
    }
}
