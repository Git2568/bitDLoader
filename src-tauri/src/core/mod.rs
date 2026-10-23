//! 公共下载任务模型。
//!
//! 本轮只定义类型和 Serde 形状，不执行 URL、路径或运行时状态转换校验。

mod task;

pub use task::*;
