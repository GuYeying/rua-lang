//! 任务句柄（ADR-065 §4）：状态机、跨 Vm 拒绝、回收后失效。
//!
//! 这些断言看着琐碎，但每一条都对应一个"错得安静"的可能：
//! 句柄在别人家里被当成自己家的、被 GC 收走之后还读到一个后来复用的格、
//! 任务失败被当成"还没好"。线程池与异步都踩在上面，所以先把它们钉住。

use rua::core::wire::Wire;
use rua::core::ErrorKind;
use rua::{JobState, Value, Vm};

fn done_int(n: i64) -> JobState {
    JobState::Done(Wire::Int(n))
}

#[test]
fn job_lifecycle() {
    let mut vm = Vm::new();
    let h = vm.new_job(JobState::Pending);
    assert!(matches!(vm.job_state(&h).unwrap(), JobState::Pending));

    let err = vm.job_take(&h).expect_err("a pending task gives no result");
    assert!(err.message.contains("not finished"), "actual: {}", err.message);

    vm.set_job_state(&h, done_int(42)).expect("store the result");
    assert_eq!(vm.job_take(&h).unwrap(), Wire::Int(42));
    // 幂等：取两次拿到同一个结果，不引入"已取走"这种新状态。
    assert_eq!(vm.job_take(&h).unwrap(), Wire::Int(42));

    vm.set_job_state(&h, JobState::Failed("division by zero".into()))
        .expect("store the failure");
    let err = vm.job_take(&h).expect_err("a failure must be reported");
    assert!(err.message.contains("task failed: division by zero"), "actual: {}", err.message);
}

#[test]
fn handle_belongs_to_one_vm() {
    let mut a = Vm::new();
    let mut b = Vm::new();
    let h = a.new_job(done_int(7));

    // 两个刚出生的 Vm 第一格都是 (0, 0) —— 只有 owner token 分得开。
    let err = b.job_take(&h).expect_err("another VM must be rejected");
    assert_eq!(err.kind, ErrorKind::StaleObject);
    assert!(
        err.message.contains("does not belong to the current VM"),
        "actual: {}",
        err.message
    );

    assert!(b.set_job_state(&h, JobState::Pending).is_err(), "must not mutate another VM state either");
    // 自己家照常。
    assert_eq!(a.job_take(&h).unwrap(), Wire::Int(7));
}

#[test]
fn host_job_is_pinned_until_resolved() {
    let mut vm = Vm::new();
    let (id, h) = vm.new_host_job();
    assert_eq!(vm.pending_host_jobs(), 1);
    assert!(matches!(vm.job_state(&h).unwrap(), JobState::Pending));
    // 宿主句柄只存在于宿主手里（脚本栈上没有），GC 必须钉住它
    vm.collect();
    assert_eq!(vm.handle_count(), 1, "a host job handle must stay rooted while pending");

    vm.resolve_host_job(id, Value::Int(41)).expect("resolve");
    assert_eq!(vm.pending_host_jobs(), 0);
    assert_eq!(vm.job_take(&h).unwrap(), Wire::Int(41));
    assert!(vm.resolve_host_job(id, Value::None).is_err(), "double resolve must error");

    vm.collect();
    assert_eq!(vm.handle_count(), 0, "after resolve the handle is no longer pinned");
}

#[test]
fn host_job_can_fail() {
    let mut vm = Vm::new();
    let (id, h) = vm.new_host_job();
    vm.fail_host_job(id, "boom").expect("fail");
    let err = vm.job_take(&h).expect_err("failed host job must report");
    assert!(err.message.contains("task failed: boom"), "actual: {}", err.message);
    assert_eq!(vm.pending_host_jobs(), 0);
    assert!(vm.fail_host_job(id, "again").is_err(), "failing twice must error");
}

#[test]
fn collected_handle_is_stale_not_wrong() {
    let mut vm = Vm::new();
    let h = vm.new_job(done_int(1));
    assert_eq!(vm.handle_count(), 1);

    // 句柄没有留在栈上，就是没人引用 —— GC 该把它收掉。
    vm.collect();
    assert_eq!(vm.handle_count(), 0, "an unreferenced handle should be collected");

    // 收掉之后旧句柄必须报错，**不能**读到后来复用这一格的别的东西。
    let err = vm.job_take(&h).expect_err("a stale handle must error");
    assert_eq!(err.kind, ErrorKind::StaleObject);
    assert!(
        err.message.contains("does not belong to the current VM"),
        "actual: {}",
        err.message
    );

    // 更狠的一条：让后面那个句柄**复用同一格**，旧句柄仍不能读到它。
    let h2 = vm.new_job(done_int(99));
    assert_eq!(vm.job_take(&h2).unwrap(), Wire::Int(99));
    assert!(
        vm.job_take(&h).is_err(),
        "after the slot is reused, the stale handle must be blocked by its generation instead of reading 99"
    );
}

#[test]
fn not_a_handle_is_a_type_error() {
    let vm = Vm::new();
    let err = vm.job_take(&Value::Int(3)).expect_err("an integer is not a handle");
    assert_eq!(err.kind, ErrorKind::TypeMismatch);
}
