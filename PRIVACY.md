# Privacy Policy — ScreenX

*Last updated: December 31, 2026*  
Public web version: https://zh6xk.github.io/screenx/privacy.html

## 1. Overview
This Privacy Policy explains how **ScreenX** ("the Application"), an open-source Windows desktop application published at https://github.com/zh6xk/screenx, accesses, uses, stores, and protects user data, including optional data obtained via Google OAuth 2.0 and YouTube API Services.

## 2. Local-Only Architecture
ScreenX runs directly on your Windows PC. The developer does **not** operate any backend server, analytics service, or external database. Screen recordings, mirrored screen video, microphone audio, and OAuth tokens are never sent to the developer or third parties.

## 3. Google & YouTube User Data Accessed
Signing in with Google is optional. When enabled by you, ScreenX accesses only:
- **Channel metadata:** YouTube channel ID and display title.
- **Live stream ingestion details:** YouTube Live RTMP ingest URL and stream key on your request.
- **Broadcast status & live chat:** Active live broadcast status (if opt-in broadcast control is enabled) and live chat messages for local display inside ScreenX.

## 4. How Data Is Used
Data is used solely on your local Windows PC to show your signed-in channel, configure your RTMP stream directly to YouTube, and display live chat / Super Chats / memberships / viewer count inside ScreenX while streaming.

## 5. Storage & Retention
OAuth tokens and cached stream settings are stored strictly locally in `%LOCALAPPDATA%\ScreenX\` and sent only to official Google/YouTube HTTPS endpoints (`oauth2.googleapis.com` and `www.googleapis.com`). Data is retained only until you click **Logout** in ScreenX or delete `%LOCALAPPDATA%\ScreenX\`.

## 6. No Sharing or Prohibited Use
ScreenX never sells, rents, or shares Google user data with third parties, and never uses it for advertising or AI/ML model training.

## 7. Google API Services User Data Policy (Limited Use)
ScreenX's use and transfer to any other app of information received from Google APIs will adhere to the [Google API Services User Data Policy](https://developers.google.com/terms/api-services-user-data-policy), including the Limited Use requirements.

## 8. YouTube Terms of Service & Google Privacy Policy
By using YouTube integration in ScreenX, you agree to the [YouTube Terms of Service](https://www.youtube.com/t/terms) and acknowledge the [Google Privacy Policy](https://policies.google.com/privacy).

## 9. Revoking Access & Deleting Data
- Click **Logout** inside ScreenX to immediately remove local tokens (`youtube_oauth.json`).
- Revoke access anytime in Google Security Settings: https://security.google.com/settings/security/permissions

## 10. Contact
For privacy inquiries, open an issue at https://github.com/zh6xk/screenx/issues.
