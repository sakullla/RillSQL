//! 随视图一起释放的界面任务。
//!
//! 等后台回执的本地任务若直接脱离，会比窗口和应用活得更久：回执晚到时应用已经释放，GPUI 会 panic。
//! 视图持有这些任务，视图释放时它们随之取消；后台那一半不受影响。

/// 视图持有的一组本地任务；登记新任务时顺带清掉已经跑完的。
#[derive(Default)]
pub struct HeldTasks(Vec<gpui_kit::Task<()>>);

impl HeldTasks {
    pub fn hold(&mut self, task: gpui_kit::Task<()>) {
        self.0.retain(|task| !task.is_ready());
        self.0.push(task);
    }
}
