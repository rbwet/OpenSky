//! Thread scheduling hints.

const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;

extern "C" {
    fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
}

/// Puts the calling thread in the user-interactive QoS class, so the scheduler
/// keeps it on performance cores and wakes it promptly. Used for the threads a
/// frame passes through. Returns false if the kernel refused.
pub fn set_user_interactive() -> bool {
    // SAFETY: affects only the calling thread; the arguments are valid constants.
    unsafe { pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0) == 0 }
}
