//! Forward paging over list endpoints that take an `after` snowflake cursor.

use std::future::Future;

use crate::error::Result;

/// Collects every page of a list that Discord returns in ascending id order
/// and pages with `after`, stopping at the first page shorter than
/// `page_size`.
///
/// `fetch` gets the cursor (`None` for the first page) and `id` reads an
/// item's snowflake; the next cursor is the highest id on the page. A page
/// whose highest id does not move past the cursor ends the walk unkept: the
/// endpoint ignored `after` and sent items already collected. A page without
/// readable ids is kept and ends the walk, since it gives no cursor.
pub(crate) async fn collect_after<T, Page>(
    page_size: usize,
    mut fetch: impl FnMut(Option<u64>) -> Page,
    id: impl Fn(&T) -> Option<u64>,
) -> Result<Vec<T>>
where
    Page: Future<Output = Result<Vec<T>>>,
{
    let mut all: Vec<T> = Vec::new();
    let mut after: Option<u64> = None;
    loop {
        let page = fetch(after).await?;
        let last: Option<u64> = page.iter().filter_map(&id).max();
        if let (Some(previous), Some(last)) = (after, last) {
            if last <= previous {
                break;
            }
        }
        let full = page.len() >= page_size;
        all.extend(page);
        match last {
            Some(last) if full => after = Some(last),
            _ => break,
        }
    }
    Ok(all)
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;
    use crate::error::DiscordError;

    /// Drives `collect_after` over scripted pages of ids, recording the
    /// cursor of every fetch.
    async fn walk(
        page_size: usize,
        pages: Vec<Result<Vec<u64>>>,
    ) -> (Result<Vec<u64>>, Vec<Option<u64>>) {
        let mut pages: VecDeque<Result<Vec<u64>>> = pages.into();
        let mut cursors: Vec<Option<u64>> = Vec::new();
        let result = collect_after(
            page_size,
            |after| {
                cursors.push(after);
                let page = pages.pop_front().expect("fetched past the last page");
                async move { page }
            },
            |id: &u64| Some(*id),
        )
        .await;
        (result, cursors)
    }

    #[tokio::test]
    async fn pages_until_a_short_page_with_the_highest_id_as_cursor() {
        let (result, cursors) = walk(2, vec![Ok(vec![1, 2]), Ok(vec![3, 4]), Ok(vec![5])]).await;
        assert_eq!(result.unwrap(), vec![1, 2, 3, 4, 5]);
        assert_eq!(cursors, vec![None, Some(2), Some(4)]);
    }

    #[tokio::test]
    async fn an_empty_page_after_a_full_one_ends_the_walk() {
        let (result, cursors) = walk(2, vec![Ok(vec![1, 2]), Ok(Vec::new())]).await;
        assert_eq!(result.unwrap(), vec![1, 2]);
        assert_eq!(cursors, vec![None, Some(2)]);
    }

    #[tokio::test]
    async fn a_page_that_ignores_the_cursor_is_not_kept_twice() {
        // An endpoint that does not page sends everything on every call.
        let (result, cursors) = walk(2, vec![Ok(vec![1, 2, 3]), Ok(vec![1, 2, 3])]).await;
        assert_eq!(
            result.unwrap(),
            vec![1, 2, 3],
            "the repeated page must be dropped, not appended"
        );
        assert_eq!(cursors, vec![None, Some(3)]);
    }

    #[tokio::test]
    async fn a_failed_page_fails_the_walk() {
        let (result, _) = walk(
            2,
            vec![Ok(vec![1, 2]), Err(DiscordError::Other("boom".into()))],
        )
        .await;
        assert!(matches!(result, Err(DiscordError::Other(_))), "{result:?}");
    }
}
