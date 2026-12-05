//! 网易云音乐支持：登录、搜索、详情、歌词、取流（含 VIP 签发）与下载。

pub mod client;
pub mod crypto;
pub mod flow;
pub mod login;

pub use client::{
    default_cookie_path, is_netease_link, parse_song_id, write_cookie_file, Client, NeteaseAuth,
    Song,
};
pub use login::LoginOptions;
