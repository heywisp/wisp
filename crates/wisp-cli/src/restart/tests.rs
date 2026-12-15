use super::*;

#[tokio::test]
async fn a_process_is_outside_unless_it_is_one_of_our_ancestors() {
    let parent = u32::try_from(rustix::process::getppid().unwrap().as_raw_pid()).unwrap();
    assert!(!outside(parent).await);
    let mut other = tokio::process::Command::new("sleep")
        .arg("30")
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    assert!(outside(other.id().unwrap()).await);
    other.kill().await.unwrap();
}
