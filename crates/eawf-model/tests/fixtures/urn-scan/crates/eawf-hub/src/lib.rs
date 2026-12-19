// A comment that mentions eawf://ABC/task/ABC-0141 is not a literal.

pub fn task_urn(workspace: &str, project: &str, repository: &str, key: &str) -> String {
    format!("eawf://{}/{}/{}/task/{}", workspace, project, repository, key)
}
