//! A Reviewer or Verifier never sets the status of the item it checks (or
//! anything under it); it reports to the role that started it.

use super::*;

#[tokio::test(flavor = "multi_thread")]
async fn a_check_role_cannot_set_the_status_of_the_item_it_checks() {
    for (n, kind) in [mast_proto::StandingRoleKind::Reviewer, mast_proto::StandingRoleKind::Verifier].into_iter().enumerate() {
        let rig = rig().await;
        let item = create_item(&rig, &format!("check-{n}"), "Checked", None).await;
        let child = create_item(&rig, &format!("check-child-{n}"), "Checked child", Some(&item)).await;
        let other = create_item(&rig, &format!("check-other-{n}"), "Elsewhere", None).await;
        assign_chat(&rig, &format!("check-assign-{n}"), CHAT, &item).await;
        rig.core.workspace.adopt_standing_role(kind, &item, CHAT, &[]).unwrap();
        let lease = rig.core.sessions.agent_tokens().mint(CHAT, "run-1", SPACE, &rig.core.device_id);
        let token = lease.token().to_owned();
        for (ix, target) in [&item, &child].into_iter().enumerate() {
            let refused = tool(&rig, &token, "work_outline_set_status", json!({
                "workItemId": target, "status": "completed", "idempotencyKey": format!("status-{ix}")
            }))
            .await
            .unwrap_err();
            assert!(refused.contains("cannot change the status of the item it checks"), "{refused}");
        }
        assert!(snapshot(&rig).item(&item).is_some_and(|it| it.status != mast_proto::WorkItemStatus::Completed));
        // Outside its item, the ordinary subtree rule answers instead.
        let outside = tool(&rig, &token, "work_outline_set_status", json!({
            "workItemId": other, "status": "active", "idempotencyKey": "status-other"
        }))
        .await
        .unwrap_err();
        assert!(!outside.contains("item it checks"), "{outside}");
        rig.core.shutdown().await;
    }
}
