// Translate interface strings only. Never walk user messages, model output or filenames.
const korean = new Map(Object.entries({
  'Queue for next turn': '다음 작업 대기열에 추가', 'Send steering message': '추가 지시 보내기',
  'Set model': '모델 설정', Connections: '연결 관리', 'Model favorites and recent': '즐겨찾기 및 최근 모델',
  'Context settings': '컨텍스트 설정', 'Keyboard shortcuts': '키보드 단축키', 'Workspaces and storage': '작업 공간 및 저장소',
  'Project scripts': '프로젝트 스크립트', 'Maximum session cost (USD)': '최대 대화 비용 (USD)',
  'Save budget': '예산 저장', 'Mark read': '읽음으로 표시', 'Mark unread': '읽지 않음으로 표시',
  Favorites: '즐겨찾기', Recent: '최근 사용', 'All models': '전체 모델', Star: '즐겨찾기 추가',
  'Remove favorite': '즐겨찾기 해제', 'New connection': '새 연결',
  Project: '프로젝트', 'Open folder': '폴더 열기', 'Rename project': '프로젝트 이름 변경',
  'No project': '프로젝트 없음', Session: '대화', 'New session': '새 대화',
  'Local agent. Commands run with the current user\'s permissions, not in a sandbox.':
    '로컬 에이전트입니다. 명령은 샌드박스가 아닌 현재 사용자 권한으로 실행됩니다.',
  Task: '작업', 'Choose model': '모델 선택', 'Switch model': '모델 전환', Run: '실행',
  'Retry unfinished turn': '미완료 작업 재시도', Queue: '대기열에 추가', Stop: '중지',
  'Preview file changes': '파일 변경 미리 보기', 'Undo last file changes': '마지막 파일 변경 취소',
  'Attach images or text': '이미지 또는 텍스트 첨부', Files: '파일', 'Git status': 'Git 상태',
  'Session history': '대화 기록', 'Service health': '서비스 상태', Inbox: '받은 편지함', Search: '검색',
  'Session actions': '대화 관리', Settings: '설정', Trash: '휴지통', Terminal: '터미널', Tools: '도구',
  Usage: '사용량', 'Web preview': '웹 미리 보기', Ready: '준비됨', 'Running…': '실행 중…', Running: '실행 중',
  Unread: '읽지 않음', running: '실행 중', unread: '읽지 않음', 'Proactive questions': '작업 중 질문 허용',
  'Thinking…': '생각 중…', 'Writing…': '작성 중…', 'Running tool…': '도구 실행 중…',
  'Answer questions': '질문에 답하기', 'Waiting for your answer': '답변 대기 중', 'Your answer': '직접 입력',
  'Send answers': '답변 보내기', 'Skip group': '질문 건너뛰기', 'Add answers to draft': '답변을 초안에 추가',
  'Choose or type an answer for every question': '모든 질문에 답을 선택하거나 입력해 주세요',
  Language: '언어', Auto: '자동', Theme: '테마', 'Reasoning summaries': '추론 요약', Notifications: '알림',
  Effort: '추론 강도', 'Progress updates': '진행 상황 표시', 'Auto resume after plan limit': '사용 한도 초기화 후 자동 재개',
  'File snapshots': '파일 스냅샷', 'Next question (one additional model request)': '다음 질문 추천 (모델 요청 1회 추가)',
  'Automatic session titles (one additional model request)': '자동 대화 제목 (모델 요청 1회 추가)',
  'Project display name (folder will not move)': '프로젝트 표시 이름 (폴더는 이동하지 않습니다)',
  'Choose an open project': '열린 프로젝트를 선택하세요', 'Project folder': '프로젝트 폴더',
  'No matches': '검색 결과 없음', Close: '닫기', Previous: '이전', Next: '다음', 'Open project': '프로젝트 열기',
  'Projects, sessions and conversations': '프로젝트 및 대화 검색', 'Find deleted sessions': '삭제된 대화 찾기',
  Rename: '이름 변경', Pin: '고정', Unpin: '고정 해제', Archive: '보관', Unarchive: '보관 해제',
  'Session title': '대화 제목', Rewind: '되감기', 'Conversation only': '대화만', 'Files only': '파일만',
  'Conversation and files': '대화와 파일', 'Check affected files': '영향받는 파일 확인',
  'Preview selected snapshot': '선택한 스냅샷 미리 보기', 'Fork after this turn': '이 작업 후 대화 분기',
  'Put files back': '파일 되돌리기', 'Put conversation back': '대화 되돌리기', 'Select a file snapshot': '파일 스냅샷 선택',
  'List models': '모델 목록', 'Use typed model': '입력한 모델 사용', 'Load available models': '사용 가능한 모델 불러오기',
  'Model ID': '모델 ID', 'Find in conversation': '대화에서 찾기', 'Save': '저장', 'Cancel': '취소',
  'Trust project instructions': '프로젝트 지침 신뢰', 'Stop trusting project instructions': '프로젝트 지침 신뢰 중지',
  'Copy': '복사', 'Download': '다운로드', 'Remove': '제거', 'Restore': '복원', 'Delete': '삭제',
  dark: '어둡게', light: '밝게', system: '시스템', bell: '소리', titles: '제목만', full: '전체', off: '끄기',
}));
let uiLanguage = 'en';
function tr(label) {
  return uiLanguage === 'ko' ? korean.get(label) ?? label : label;
}
const shellLabels = [];
function localize(preference) {
  uiLanguage = preference === 'ko' || (preference !== 'en' && globalThis.navigator?.language?.startsWith('ko'))
    ? 'ko' : 'en';
  document.documentElement.lang = uiLanguage;
  if (!shellLabels.length) {
    for (const element of document.querySelectorAll('#app header label, #app header button, #app>p small, '
      + '#run label, #run button, #app>.buttons button')) {
      for (const node of element.childNodes) {
        if (node.nodeType === 3 && korean.has(node.data.trim())) shellLabels.push([node, node.data]);
      }
    }
  }
  for (const [node, text] of shellLabels) node.data = text.replace(text.trim(), tr(text.trim()));
  sessionMenuKey = undefined;
  controls();
}
