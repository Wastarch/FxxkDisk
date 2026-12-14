//! 元素扩展方法。
//!
//! gpui-base 0.13 未提供 `when`，但条件化构建元素树是高频需求
//! （"满足条件才添加这个子元素"）。补一个语义等价的扩展 trait，
//! 避免在每处都写成 `if cond { ... } else { ... }` 破坏链式调用。

/// 条件化构建。
pub trait ElementWhenExt: Sized {
    /// 条件成立时应用 `f`，否则原样返回。
    ///
    /// 与 `if` 的区别只是保持链式写法，不产生额外类型。
    fn when<F>(self, condition: bool, f: F) -> Self
    where
        F: FnOnce(Self) -> Self;

    /// 条件不成立时应用 `f`。
    fn unless<F>(self, condition: bool, f: F) -> Self
    where
        F: FnOnce(Self) -> Self,
    {
        self.when(!condition, f)
    }
}

impl<T> ElementWhenExt for T {
    fn when<F>(self, condition: bool, f: F) -> Self
    where
        F: FnOnce(Self) -> Self,
    {
        if condition { f(self) } else { self }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn when_applies_only_when_true() {
        let result = 1.when(true, |v| v + 10);
        assert_eq!(result, 11);

        let result = 1.when(false, |v| v + 10);
        assert_eq!(result, 1, "条件不成立时应原样返回");
    }

    #[test]
    fn unless_is_inverse_of_when() {
        assert_eq!(1.unless(true, |v| v + 10), 1);
        assert_eq!(1.unless(false, |v| v + 10), 11);
    }

    #[test]
    fn chaining_multiple_when() {
        let r = 0
            .when(true, |v| v + 1)
            .when(false, |v| v + 100)
            .when(true, |v| v + 10);
        assert_eq!(r, 11);
    }
}
