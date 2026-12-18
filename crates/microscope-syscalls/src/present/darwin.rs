//! Darwin (macOS) BSD constants, errno tables, and Mach `kern_return_t`
//! error names for syscall formatting on all hosts (including Linux and WASM).

pub const AT_FDCWD: i32 = -2;

/// Darwin BSD errno table from Apple SDK `<sys/errno.h>`.
pub const ERRNOS: &[(u16, &str, &str)] = &[
    (1, "EPERM", "Operation not permitted"),
    (2, "ENOENT", "No such file or directory"),
    (3, "ESRCH", "No such process"),
    (4, "EINTR", "Interrupted system call"),
    (5, "EIO", "Input/output error"),
    (6, "ENXIO", "Device not configured"),
    (7, "E2BIG", "Argument list too long"),
    (8, "ENOEXEC", "Exec format error"),
    (9, "EBADF", "Bad file descriptor"),
    (10, "ECHILD", "No child processes"),
    (11, "EDEADLK", "Resource deadlock avoided"),
    (12, "ENOMEM", "Cannot allocate memory"),
    (13, "EACCES", "Permission denied"),
    (14, "EFAULT", "Bad address"),
    (15, "ENOTBLK", "Block device required"),
    (16, "EBUSY", "Device / Resource busy"),
    (17, "EEXIST", "File exists"),
    (18, "EXDEV", "Cross-device link"),
    (19, "ENODEV", "Operation not supported by device"),
    (20, "ENOTDIR", "Not a directory"),
    (21, "EISDIR", "Is a directory"),
    (22, "EINVAL", "Invalid argument"),
    (23, "ENFILE", "Too many open files in system"),
    (24, "EMFILE", "Too many open files"),
    (25, "ENOTTY", "Inappropriate ioctl for device"),
    (26, "ETXTBSY", "Text file busy"),
    (27, "EFBIG", "File too large"),
    (28, "ENOSPC", "No space left on device"),
    (29, "ESPIPE", "Illegal seek"),
    (30, "EROFS", "Read-only file system"),
    (31, "EMLINK", "Too many links"),
    (32, "EPIPE", "Broken pipe"),
    (33, "EDOM", "Numerical argument out of domain"),
    (34, "ERANGE", "Result too large"),
    (35, "EAGAIN", "Resource temporarily unavailable"),
    (36, "EINPROGRESS", "Operation now in progress"),
    (37, "EALREADY", "Operation already in progress"),
    (38, "ENOTSOCK", "Socket operation on non-socket"),
    (39, "EDESTADDRREQ", "Destination address required"),
    (40, "EMSGSIZE", "Message too long"),
    (41, "EPROTOTYPE", "Protocol wrong type for socket"),
    (42, "ENOPROTOOPT", "Protocol not available"),
    (43, "EPROTONOSUPPORT", "Protocol not supported"),
    (44, "ESOCKTNOSUPPORT", "Socket type not supported"),
    (45, "ENOTSUP", "Operation not supported"),
    (46, "EPFNOSUPPORT", "Protocol family not supported"),
    (
        47,
        "EAFNOSUPPORT",
        "Address family not supported by protocol family",
    ),
    (48, "EADDRINUSE", "Address already in use"),
    (49, "EADDRNOTAVAIL", "Can't assign requested address"),
    (50, "ENETDOWN", "Network is down"),
    (51, "ENETUNREACH", "Network is unreachable"),
    (52, "ENETRESET", "Network dropped connection on reset"),
    (53, "ECONNABORTED", "Software caused connection abort"),
    (54, "ECONNRESET", "Connection reset by peer"),
    (55, "ENOBUFS", "No buffer space available"),
    (56, "EISCONN", "Socket is already connected"),
    (57, "ENOTCONN", "Socket is not connected"),
    (58, "ESHUTDOWN", "Can't send after socket shutdown"),
    (59, "ETOOMANYREFS", "Too many references: can't splice"),
    (60, "ETIMEDOUT", "Operation timed out"),
    (61, "ECONNREFUSED", "Connection refused"),
    (62, "ELOOP", "Too many levels of symbolic links"),
    (63, "ENAMETOOLONG", "File name too long"),
    (64, "EHOSTDOWN", "Host is down"),
    (65, "EHOSTUNREACH", "No route to host"),
    (66, "ENOTEMPTY", "Directory not empty"),
    (67, "EPROCLIM", "Too many processes"),
    (68, "EUSERS", "Too many users"),
    (69, "EDQUOT", "Disc quota exceeded"),
    (70, "ESTALE", "Stale NFS file handle"),
    (71, "EREMOTE", "Too many levels of remote in path"),
    (72, "EBADRPC", "RPC struct is bad"),
    (73, "ERPCMISMATCH", "RPC version wrong"),
    (74, "EPROGUNAVAIL", "RPC prog. not avail"),
    (75, "EPROGMISMATCH", "Program version wrong"),
    (76, "EPROCUNAVAIL", "Bad procedure for program"),
    (77, "ENOLCK", "No locks available"),
    (78, "ENOSYS", "Function not implemented"),
    (79, "EFTYPE", "Inappropriate file type or format"),
    (80, "EAUTH", "Authentication error"),
    (81, "ENEEDAUTH", "Need authenticator"),
    (82, "EPWROFF", "Device power is off"),
    (83, "EDEVERR", "Device error"),
    (84, "EOVERFLOW", "Value too large to be stored in data type"),
    (85, "EBADEXEC", "Bad executable"),
    (86, "EBADARCH", "Bad CPU type in executable"),
    (87, "ESHLIBVERS", "Shared library version mismatch"),
    (88, "EBADMACHO", "Malformed Macho file"),
    (89, "ECANCELED", "Operation canceled"),
    (90, "EIDRM", "Identifier removed"),
    (91, "ENOMSG", "No message of desired type"),
    (92, "EILSEQ", "Illegal byte sequence"),
    (93, "ENOATTR", "Attribute not found"),
    (94, "EBADMSG", "Bad message"),
    (95, "EMULTIHOP", "Reserved"),
    (96, "ENODATA", "No message available on STREAM"),
    (97, "ENOLINK", "Reserved"),
    (98, "ENOSR", "No STREAM resources"),
    (99, "ENOSTR", "Not a STREAM"),
    (100, "EPROTO", "Protocol error"),
    (101, "ETIME", "STREAM ioctl timeout"),
    (102, "EOPNOTSUPP", "Operation not supported on socket"),
    (103, "ENOPOLICY", "No such policy registered"),
    (104, "ENOTRECOVERABLE", "State not recoverable"),
    (105, "EOWNERDEAD", "Previous owner died"),
    (106, "EQFULL", "Interface output queue is full"),
];

/// Core XNU Mach `kern_return_t` error codes from `<mach/kern_return.h>`.
pub const MACH_ERRORS: &[(u16, &str, &str)] = &[
    (
        1,
        "KERN_INVALID_ADDRESS",
        "Specified address is not currently valid",
    ),
    (
        2,
        "KERN_PROTECTION_FAILURE",
        "Specified memory is valid, but does not permit the required access",
    ),
    (
        3,
        "KERN_NO_SPACE",
        "The address range specified is already in use",
    ),
    (
        4,
        "KERN_INVALID_ARGUMENT",
        "The function requested was not applicable to this type of argument",
    ),
    (5, "KERN_FAILURE", "The function could not be performed"),
    (
        6,
        "KERN_RESOURCE_SHORTAGE",
        "A system resource could not be allocated",
    ),
    (
        7,
        "KERN_NOT_RECEIVER",
        "The specified port is not a receive right",
    ),
    (8, "KERN_NO_ACCESS", "Bogus access restriction"),
    (9, "KERN_MEMORY_FAILURE", "Memory page has been corrupted"),
    (10, "KERN_MEMORY_ERROR", "Memory object error"),
    (14, "KERN_ABORTED", "The operation was aborted"),
    (
        15,
        "KERN_INVALID_NAME",
        "The name doesn't denote a right in the task",
    ),
    (16, "KERN_INVALID_TASK", "Target task isn't an active task"),
    (
        17,
        "KERN_INVALID_RIGHT",
        "The name denotes a right, but not an appropriate right",
    ),
    (18, "KERN_INVALID_VALUE", "A blatant range error"),
    (
        19,
        "KERN_UREFS_OVERFLOW",
        "Operation would overflow limit on user-references",
    ),
    (
        20,
        "KERN_INVALID_CAPABILITY",
        "The supplied port right was not a capability",
    ),
    (
        21,
        "KERN_RIGHT_EXISTS",
        "The task already has send or receive rights for the port",
    ),
    (22, "KERN_INVALID_HOST", "Target host isn't actually a host"),
    (
        23,
        "KERN_MEMORY_PRESENT",
        "An attempt was made to supply precious data already present",
    ),
    (
        37,
        "KERN_TERMINATED",
        "The target object has been terminated",
    ),
    (46, "KERN_NOT_SUPPORTED", "Operation not supported"),
    (49, "KERN_OPERATION_TIMED_OUT", "Operation timed out"),
    (50, "KERN_DENIED", "Operation denied"),
];

#[must_use]
pub fn bsd_errno(code: u16) -> Option<(&'static str, &'static str)> {
    ERRNOS
        .binary_search_by_key(&code, |&(n, _, _)| n)
        .ok()
        .and_then(|idx| ERRNOS.get(idx))
        .map(|&(_, name, msg)| (name, msg))
}

#[must_use]
pub fn mach_error(code: u16) -> Option<(&'static str, &'static str)> {
    MACH_ERRORS
        .binary_search_by_key(&code, |&(n, _, _)| n)
        .ok()
        .and_then(|idx| MACH_ERRORS.get(idx))
        .map(|&(_, name, msg)| (name, msg))
}

#[cfg(test)]
#[test]
fn darwin_tables_sorted_and_well_known_codes_resolve() {
    assert!(ERRNOS.windows(2).all(|w| w[0].0 < w[1].0));
    assert!(MACH_ERRORS.windows(2).all(|w| w[0].0 < w[1].0));
    assert_eq!(AT_FDCWD, -2);
    assert_eq!(bsd_errno(2).map(|(n, _)| n), Some("ENOENT"));
    assert_eq!(bsd_errno(35).map(|(n, _)| n), Some("EAGAIN"));
    assert_eq!(bsd_errno(78).map(|(n, _)| n), Some("ENOSYS"));
    assert_eq!(bsd_errno(89).map(|(n, _)| n), Some("ECANCELED"));
    assert_eq!(mach_error(16).map(|(n, _)| n), Some("KERN_INVALID_TASK"));
    assert_eq!(mach_error(37).map(|(n, _)| n), Some("KERN_TERMINATED"));
}
